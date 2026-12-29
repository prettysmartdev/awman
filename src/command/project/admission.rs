//! Target-owned issue, one-shot enqueue and worker revalidation. Only owner-local
//! callers are currently supported: API-key adoption is explicitly refused.
use super::session::{BindingAuthorizer, ProjectSessionBinder};
use crate::command::launch::{host_settings_recovery::CancelFlag, off_executor};
use crate::command::worker::project::{admit, resume, AdmittedProjectJob};
use crate::command::{
    daemon_api::worker::WorkerApi,
    dispatch::{BuildContext, Engines},
    error::{CommandError, ProjectOpErrorData},
    session_create::SessionCreatePolicy,
};
use crate::data::project::ProjectErrorCode;
use crate::data::{
    config::{EffectiveConfig, LaunchMode},
    fs::api_db::CommandRecord,
    project::{
        admission::{store::*, *},
        *,
    },
    session::{AgentName, Session, SessionOpenOptions},
};
use std::sync::atomic::{AtomicBool, Ordering};

pub mod queue;

/// The only admission caller binding currently issued: the local owner. One
/// constant, so every checkpoint compares the same value.
pub const OWNER_CALLER: &str = "owner";

pub fn require_direct_job_admission(ctx: &BuildContext) -> Result<(), CommandError> {
    if ctx.session.project_membership().is_some()
        && matches!(
            ctx.caller.frontend(),
            crate::command::dispatch::catalogue::FrontendKind::Daemon {
                feature: crate::data::daemon_state::FeatureName::Worker,
                ..
            }
        )
    {
        return Err(refusal(AdmissionRefusal::Unknown));
    }
    Ok(())
}
pub fn refusal(reason: AdmissionRefusal) -> CommandError {
    CommandError::Project(ProjectOpErrorData {
        code: reason.code(),
        message: reason.code().as_str().into(),
    })
}
pub fn storage(error: AdmissionStoreError) -> CommandError {
    match error {
        AdmissionStoreError::Refused(reason) => refusal(reason),
        AdmissionStoreError::Storage(_) => CommandError::Project(ProjectOpErrorData {
            code: ProjectErrorCode::ProjectAdmissionStorage,
            message: "private admission state unavailable".into(),
        }),
    }
}
fn now() -> u64 {
    awman_time::Utc::now().timestamp().max(0) as u64
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionCaller {
    pub principal: String,
    pub local_owner: bool,
}
pub struct ProjectAdmissions {
    caller: AdmissionCaller,
}
impl ProjectAdmissions {
    pub fn new(caller: AdmissionCaller) -> Self {
        Self { caller }
    }
    fn owner(&self) -> Result<(), CommandError> {
        if !self.caller.local_owner || self.caller.principal != OWNER_CALLER {
            return Err(CommandError::Project(ProjectOpErrorData {
                code: ProjectErrorCode::ProjectAdmissionAdoptionRequired,
                message: "project job admission requires the local owner; API-key adoption is not supported".into(),
            }));
        }
        Ok(())
    }
    pub async fn issue(
        &self,
        api: &WorkerApi,
        project: ProjectId,
        request: ProjectAdmissionRequest,
    ) -> Result<ProjectAdmissionResponse, CommandError> {
        self.owner()?;
        if !api.push_enabled() {
            return Err(refusal(AdmissionRefusal::Unauthorized));
        }
        let engines = target_engines(api);
        let policy = target_policy(api);
        let admissions = Self::new(self.caller.clone());
        // Dropping the request also cancels the blocking settings scan.
        let guard = CancelFlag::linked(None);
        let cancelled = guard.flag.clone();
        off_executor(move || {
            let seed = target_seed(
                &engines,
                &policy,
                project,
                request.primary,
                request.subdir.clone(),
            )?;
            admissions.issue_prepared(&seed, &engines, &policy, request, &cancelled)
        })
        .await
    }
    /// Images are required to have completed target preparation (e.g. ready).
    /// Inspection is synchronous and never falls back to a mutable tag at launch.
    pub fn issue_prepared(
        &self,
        seed: &Session,
        engines: &Engines,
        policy: &SessionCreatePolicy,
        request: ProjectAdmissionRequest,
        cancelled: &AtomicBool,
    ) -> Result<ProjectAdmissionResponse, CommandError> {
        use ring::rand::{SecureRandom, SystemRandom};
        self.owner()?;
        if request.queue_deadline.is_some_and(|d| d <= now()) {
            return Err(refusal(AdmissionRefusal::Expired));
        }
        let pin = seed.project().ok_or(CommandError::ProjectPlanMissing)?;
        let mut reference = pin.launch_ref(String::new());
        reference.admission_token = None;
        if request.primary.is_some_and(|p| p != pin.primary) || request.subdir != pin.subdir {
            return Err(refusal(AdmissionRefusal::ProjectChanged));
        }
        let names = if request.agents.is_empty() {
            vec![seed.configured_agent()]
        } else {
            request
                .agents
                .iter()
                .map(AgentName::new)
                .collect::<Result<Vec<_>, _>>()?
        };
        supported_delivery(seed, engines, &names, cancelled)?;
        let admitted = admit(
            seed,
            &reference,
            &BindingAuthorizer::ApiPolicy {
                policy,
                git: engines.git_engine.as_ref(),
            },
            engines,
            &names,
            crate::data::workspace::WorkspaceAccess::from_read_only(request.read_only),
            LaunchMode::Stdio,
        )?;
        let store = AdmissionStore::from_env(seed.env())?;
        let mut entropy = [0; ADMISSION_TOKEN_BYTES];
        SystemRandom::new()
            .fill(&mut entropy)
            .map_err(|_| refusal(AdmissionRefusal::Unsupported))?;
        let token = AdmissionToken::from_entropy(entropy);
        let record = AdmissionRecord {
            version: AdmissionSnapshotVersion::CURRENT,
            token_hash: token.hash(),
            binding: AdmissionBinding {
                target: store.target().map_err(storage)?,
                caller: self.caller.principal.clone(),
                project_id: admitted.snapshot.project_id(),
                run_id: admitted.snapshot.run_id(),
                job_id: None,
            },
            identities: admitted.snapshot.admission_identities()?,
            issued_at: now(),
            queue_deadline: request.queue_deadline,
            state: AdmissionState::Issued,
        };
        let response = ProjectAdmissionResponse {
            admission_token: token.expose(),
            run_id: record.binding.run_id,
            snapshot_version: record.version,
            expires_at: record.unstarted_expiry(),
        };
        if cancelled.load(Ordering::Relaxed) {
            return Err(CommandError::Aborted);
        }
        store.issue(record).map_err(storage)?;
        Ok(response)
    }
    pub fn revoke(
        &self,
        api: &WorkerApi,
        project: ProjectId,
        request: ProjectRevokeRequest,
    ) -> Result<serde_json::Value, CommandError> {
        self.owner()?;
        let store = AdmissionStore::from_env(api.sessions.env())?;
        let record = store
            .for_run(request.revoke_run)
            .map_err(storage)?
            .ok_or_else(|| refusal(AdmissionRefusal::Unknown))?;
        if record.record.binding.project_id != project {
            return Err(refusal(AdmissionRefusal::ProjectChanged));
        }
        let previous = store
            .revoke(request.revoke_run, OWNER_CALLER)
            .map_err(storage)?;
        // A started run is not stopped here: its next checkpoint refuses it.
        Ok(serde_json::json!({
            "revoked": true,
            "effective": if previous == AdmissionState::Started { "next_checkpoint" } else { "immediately" },
        }))
    }
    pub async fn enqueue(
        &self,
        api: &WorkerApi,
        project: ProjectId,
        request: ProjectEnqueueRequest,
    ) -> Result<serde_json::Value, CommandError> {
        self.owner()?;
        if !api.push_enabled() {
            return Err(refusal(AdmissionRefusal::Unauthorized));
        }
        if request.prompt.trim().is_empty() || request.prompt.len() > 1024 * 1024 {
            return Err(refusal(AdmissionRefusal::Unsupported));
        }
        let token = AdmissionToken::parse(&request.admission_token)
            .map_err(|_| refusal(AdmissionRefusal::Unknown))?;
        let store = AdmissionStore::from_env(api.sessions.env())?;
        let record = store
            .presented(
                &token,
                &store.target().map_err(storage)?,
                &self.caller.principal,
                project,
                now(),
            )
            .map_err(storage)?;
        let snapshot =
            ProjectRunStore::from_env(api.sessions.env())?.load(record.binding.run_id)?;
        let session = api
            .sessions
            .get_by_key(&request.session_id)
            .ok_or_else(|| refusal(AdmissionRefusal::JobMismatch))?;
        let seed = session.read().await.clone();
        if seed.project_membership() != Some(&snapshot.pin().membership()) {
            return Err(refusal(AdmissionRefusal::JobMismatch));
        }
        use crate::data::fs::api_db::SessionCommandAdmission;
        let admission = api.store.command_admission(&request.session_id)?;
        if admission == SessionCommandAdmission::CleanupPending {
            return Err(CommandError::SessionCleanupPending);
        }
        // Whoever holds the token is not the session's owner.
        api.leases.permit(&request.session_id, None)?;
        if !api
            .lifecycle()
            .setup_readiness(&request.session_id)
            .await
            .is_ready()
            || admission != SessionCommandAdmission::Accepted
        {
            return Err(refusal(AdmissionRefusal::Unauthorized));
        }
        let engines = target_engines(api);
        let policy = target_policy(api);
        let guard = CancelFlag::linked(None);
        let cancelled = guard.flag.clone();
        let (record, _verified) = off_executor(move || {
            let verified = verify(&seed, &engines, &policy, &record, &cancelled)?;
            Ok((record, verified))
        })
        .await?;
        let command_id = crate::data::ids::CommandId::new().to_string();
        let args = vec!["--".to_owned(), request.prompt];
        let args_json =
            serde_json::to_string(&args).map_err(|_| refusal(AdmissionRefusal::Unsupported))?;
        let mut binding = record.binding;
        binding.job_id = Some(command_id.clone());
        // Consume before publishing. A crash here burns the token and cannot
        // create a second job, even if the first response was lost.
        store
            .enqueue(
                &token,
                &binding,
                intent_digest(&request.session_id, "exec prompt", &args_json),
                now(),
            )
            .map_err(storage)?;
        crate::data::worker::job_store::JobStore::open(api.store.clone())?.insert_target_job(
            &command_id,
            &crate::data::worker::JobOrigin::Push {
                session_id: request.session_id.clone(),
                command_id: command_id.clone(),
            },
            &crate::data::worker::JobSpec {
                command: vec!["exec".into(), "prompt".into()],
                args: args.clone(),
                interaction: crate::data::config::daemon::Interaction::Headless,
                workspace: crate::data::worker::JobWorkspace::Local {
                    workdir: snapshot.pin().primary_binding().host_root.clone(),
                },
            },
            binding.run_id,
            &record.token_hash,
        )?;
        api.paths
            .prepare_command_dir(&request.session_id, &command_id)?;
        api.store.enqueue_command_with_terms(
            &command_id,
            &request.session_id,
            "exec prompt",
            &args_json,
            &api.paths
                .command_log_path(&request.session_id, &command_id)
                .to_string_lossy(),
            &Default::default(),
            &crate::data::daemon_state::CommandRequestContext {
                profile_owner: true,
                direct: true,
                ..Default::default()
            },
            Default::default(),
        )?;
        Ok(
            serde_json::json!({"id": command_id, "command_id": command_id, "session_id": request.session_id, "status": "queued"}),
        )
    }
}
fn supported_delivery(
    seed: &Session,
    engines: &Engines,
    names: &[AgentName],
    cancelled: &AtomicBool,
) -> Result<(), CommandError> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(CommandError::Aborted);
    }
    let pin = seed.project().ok_or(CommandError::ProjectPlanMissing)?;
    // Prompt jobs select a single agent. Workflow pools require a frozen
    // workflow graph and are refused until that delivery is implemented.
    if names.len() != 1 {
        return Err(refusal(AdmissionRefusal::Unsupported));
    }
    // A live keychain lookup is not a frozen provider reference. Even an
    // empty keychain today could acquire credentials before dequeue.
    if seed.effective_config().auth_mode() == crate::data::config::AgentAuthMode::Keychain {
        return Err(CommandError::Project(ProjectOpErrorData {
            code: ProjectErrorCode::ProjectAdmissionUnsupported,
            message: "queued agent authentication requires frozen provider references; disable keychain delivery for credential-free jobs".into(),
        }));
    }
    let overlays = seed.collected_overlays(Vec::new(), None, None)?;
    if overlays.docker.effective()
        || !overlays.directories.is_empty()
        || !overlays.env_passthrough.is_empty()
        || overlays.include_all_skills
        || !overlays.named_skills.is_empty()
        || overlays
            .context_overlays
            .iter()
            .any(|s| s.scope == crate::data::config::overlays::ContextScope::Workflow)
    {
        return Err(refusal(AdmissionRefusal::Unsupported));
    }
    for agent in names {
        let definition = engines.agent_engine.resolve_definition(seed, agent)?;
        if agent.as_str() == "aw" {
            use crate::command::commands::aw_manifest_trust;
            let mut run = aw_manifest_trust::base(engines, seed, agent)?;
            aw_manifest_trust::unattended(&engines.agent_engine, seed, agent, &mut run)?;
        }
        crate::command::worker::project::refuse_unfrozen_skills(seed, pin, &definition)?;
        if definition
            .session_storage_dirs
            .iter()
            .any(|d| d.seed_from_home.is_some())
            || !matches!(
                definition.settings_mount,
                crate::engine::agent::definition::SettingsMount::None
                    | crate::engine::agent::definition::SettingsMount::Direct(_)
                    | crate::engine::agent::definition::SettingsMount::Aw
            )
        {
            return Err(refusal(AdmissionRefusal::Unsupported));
        }
        // Empty private directories provide writable storage, not host
        // configuration. Any seeded content still needs frozen delivery.
        if engines
            .overlay_engine
            .delivers_project_host_settings(
                agent,
                &definition,
                engines
                    .overlay_engine
                    .host_copy_policy(&seed.effective_config(), agent, &definition)?
                    .as_ref(),
                cancelled,
            )
            .map_err(|error| match error {
                crate::engine::error::EngineError::HostSettingsCopyCancelled => {
                    CommandError::Aborted
                }
                error => error.into(),
            })?
        {
            return Err(CommandError::Project(ProjectOpErrorData {
                code: ProjectErrorCode::ProjectAdmissionUnsupported,
                message: "queued agent settings and credentials need frozen provider delivery"
                    .into(),
            }));
        }
    }
    Ok(())
}
fn target_engines(api: &WorkerApi) -> Engines {
    let mut engines = api.engines.clone();
    if let Some(config) = api.live_config.read().expect("worker config lock").as_ref() {
        engines.global_config = std::sync::Arc::new(config.config().clone());
    }
    engines
}
fn target_policy(api: &WorkerApi) -> SessionCreatePolicy {
    let dirs = crate::command::daemon_api::worker::workdirs(api);
    SessionCreatePolicy::new(
        dirs.iter()
            .filter(|d| d.kind == crate::command::daemon_api::worker::WorkdirKind::Allow)
            .map(|d| d.path.clone())
            .collect(),
        api.paths.session_dir("project-admission"),
    )
    .with_workdir_roots(
        dirs.iter()
            .filter(|d| d.kind == crate::command::daemon_api::worker::WorkdirKind::Root)
            .map(|d| d.path.clone())
            .collect(),
    )
}
pub fn target_seed(
    engines: &Engines,
    policy: &SessionCreatePolicy,
    project: ProjectId,
    primary: Option<RepoBindingId>,
    subdir: Option<String>,
) -> Result<Session, CommandError> {
    let env = engines.git_engine.env();
    let store = ProjectStore::from_env(env)?;
    let binder = ProjectSessionBinder::new(&store, &engines.git_engine).with_env(env);
    let (membership, pin) = binder.membership_for_tab(
        project,
        primary,
        subdir,
        &BindingAuthorizer::ApiPolicy {
            policy,
            git: engines.git_engine.as_ref(),
        },
    )?;
    let root = pin.primary_binding().host_root.clone();
    let mut seed = Session::open_at_directory_root(
        root,
        SessionOpenOptions {
            env: Some(env.clone()),
            project: Some(membership),
            ..Default::default()
        },
    )?;
    binder.pin_for_invocation(
        &mut seed,
        &BindingAuthorizer::ApiPolicy {
            policy,
            git: engines.git_engine.as_ref(),
        },
    )?;
    let mut layers = seed.effective_config().layers().clone();
    layers.global = (*engines.global_config).clone();
    let effective =
        EffectiveConfig::resolve(layers, seed.effective_config().flags().clone(), env.clone())?;
    let mut layers = effective.layers().clone();
    layers.global =
        crate::data::config::effective::process_binding::ProcessBinding::from_config(&effective)?
            .snapshot(&effective);
    seed.replace_config(EffectiveConfig::resolve(
        layers,
        effective.flags().clone(),
        env.clone(),
    )?)?;
    Ok(seed)
}
fn verify(
    seed: &Session,
    engines: &Engines,
    policy: &SessionCreatePolicy,
    record: &AdmissionRecord,
    cancelled: &AtomicBool,
) -> Result<AdmittedProjectJob, CommandError> {
    let snapshot = ProjectRunStore::from_env(seed.env())?.load(record.binding.run_id)?;
    if snapshot.project_id() != record.binding.project_id
        || snapshot.admission_identities()? != record.identities
    {
        return Err(refusal(AdmissionRefusal::ProjectChanged));
    }
    let agents = snapshot
        .agents()
        .map(AgentName::new)
        .collect::<Result<Vec<_>, _>>()?;
    let job = crate::data::worker::ProjectJobSpec {
        spec: crate::data::worker::JobSpec {
            command: vec!["exec".into(), "prompt".into()],
            args: Vec::new(),
            interaction: crate::data::config::daemon::Interaction::Headless,
            workspace: crate::data::worker::JobWorkspace::Local {
                workdir: snapshot.pin().primary_binding().host_root.clone(),
            },
        },
        project: Some(snapshot.pin().launch_ref(snapshot.run_id().to_string())),
        project_run: Some(snapshot.run_id()),
        context_identities: snapshot.context_identities().clone(),
    };
    let fresh = target_seed(
        engines,
        policy,
        snapshot.project_id(),
        Some(snapshot.pin().primary),
        snapshot.pin().subdir.clone(),
    )?;
    supported_delivery(&fresh, engines, &agents, cancelled)?;
    resume(
        &fresh,
        &job,
        &BindingAuthorizer::ApiPolicy {
            policy,
            git: engines.git_engine.as_ref(),
        },
        engines,
        &agents,
    )
}
pub fn intent_digest(session: &str, command: &str, args: &str) -> String {
    crate::data::fs::hash::sha256_hex(
        serde_json::to_vec(&(session, command, args)).expect("strings serialize"),
    )
}
/// Called by the production worker before dispatch; no client reference is used.
pub fn dequeue(
    seed: &Session,
    engines: &Engines,
    policy: &SessionCreatePolicy,
    command: &CommandRecord,
    cancelled: &AtomicBool,
) -> Result<Option<AdmittedProjectJob>, CommandError> {
    let store = AdmissionStore::from_env(seed.env())?;
    let Some(stored) = store.for_job(&command.id).map_err(storage)? else {
        if seed.project_membership().is_some() {
            return Err(refusal(AdmissionRefusal::Unknown));
        }
        return Ok(None);
    };
    if command.listener != "local"
        || stored.record.binding.caller != OWNER_CALLER
        || stored.record.binding.target != store.target().map_err(storage)?
    {
        return Err(refusal(AdmissionRefusal::Unauthorized));
    }
    let mut admitted = verify(seed, engines, policy, &stored.record, cancelled)?;
    if cancelled.load(Ordering::Relaxed) {
        return Err(CommandError::Aborted);
    }
    store
        .start(
            &stored.record.binding,
            &intent_digest(&command.session_id, &command.subcommand, &command.args),
            now(),
        )
        .map_err(storage)?;
    admitted.admission = Some(stored.record.binding);
    Ok(Some(admitted))
}
/// Last policy check, immediately before the command resolves container options.
pub fn check_launch(
    session: &Session,
    engines: &Engines,
    binding: &AdmissionBinding,
    cancelled: &AtomicBool,
) -> Result<(), CommandError> {
    let store = AdmissionStore::from_env(session.env())?;
    if binding.target != store.target().map_err(storage)? || binding.caller != OWNER_CALLER {
        return Err(refusal(AdmissionRefusal::Unauthorized));
    }
    store.check_started(binding).map_err(storage)?;
    // Re-read current target security. Any change revokes instead of widening.
    // The target policy can be visible in two places at this point: the
    // configuration on disk and the daemon's live configuration the job was
    // dequeued under (carried in `engines`). Either one narrowing it narrows
    // the launch; neither can widen it.
    let current = crate::data::config::ConfigLayers::load(session.env(), None, Default::default())?;
    let mut live_layers = current.clone();
    live_layers.global = (*engines.global_config).clone();
    let config = EffectiveConfig::resolve(current, Default::default(), session.env().clone())?;
    let live = EffectiveConfig::resolve(live_layers, Default::default(), session.env().clone())?;
    if [&config, &live]
        .iter()
        .any(|c| !c.daemon().worker.enabled || !c.daemon().worker.push_enabled)
    {
        return Err(refusal(AdmissionRefusal::Revoked));
    }
    let narrowest = |list: fn(&EffectiveConfig) -> Vec<String>| -> Vec<std::path::PathBuf> {
        let live = list(&live);
        list(&config)
            .into_iter()
            .filter(|dir| live.contains(dir))
            .map(Into::into)
            .collect()
    };
    let policy = SessionCreatePolicy::new(
        narrowest(EffectiveConfig::worker_push_work_dirs),
        std::path::PathBuf::new(),
    )
    .with_workdir_roots(narrowest(EffectiveConfig::worker_push_work_dir_roots));
    let mut current_engines = engines.clone();
    current_engines.global_config = std::sync::Arc::new(config.layers().global.clone());
    let stored = store
        .for_job(
            binding
                .job_id
                .as_deref()
                .ok_or_else(|| refusal(AdmissionRefusal::JobMismatch))?,
        )
        .map_err(storage)?
        .ok_or_else(|| refusal(AdmissionRefusal::Unknown))?;
    let _verified = verify(
        session,
        &current_engines,
        &policy,
        &stored.record,
        cancelled,
    )?;
    let snapshot = ProjectRunStore::from_env(session.env())?.load(binding.run_id)?;
    let reference = snapshot.pin().launch_ref(snapshot.run_id().to_string());
    let project_store = ProjectStore::from_env(session.env())?;
    ProjectSessionBinder::new(&project_store, &engines.git_engine)
        .with_env(session.env())
        .resolve_launch_ref(
            &reference,
            &BindingAuthorizer::ApiPolicy {
                policy: &policy,
                git: engines.git_engine.as_ref(),
            },
        )?;
    Ok(())
}
