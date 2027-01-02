//! Profile admission and closure policy. The OS lease spans a complete run;
//! durable ownership fences a surviving guest after an awman crash.
use super::profile_recovery::{self, ProfileRecovery, RunHistory, Unproven};
use crate::command::error::CommandError;
use crate::data::fs::agent_profiles::*;
use crate::data::fs::DataPaths;
use crate::data::ids::ExecutionId;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::{AgentName, Session};
use crate::data::settings_profile::{NativeSessionId, ProfileState, SettingsProfileName};
use crate::engine::agent::profile_state::{ProfileRunState, ProfileStateSpec};
use crate::engine::agent::{AgentDefinition, AgentRunOptions};
use crate::engine::agent_runtime::{
    launch_client::LaunchClient, AgentRuntimeEngine, StopOutcome, StopRequest,
};
use crate::engine::error::EngineError;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const EXECUTION_LABEL: &str = "awman.profile-execution";

/// Why a run's history was withheld: its output did not finish draining.
const OUTPUT_INCOMPLETE: &str = crate::data::agent_failure::OUTPUT_INCOMPLETE;
/// Recovery for an Antigravity profile saved before its CLI settings and
/// onboarding state were part of the profile layout. Nothing is migrated,
/// reseeded or deleted.
const ANTIGRAVITY_LAYOUT_RECOVERY: &str = "this profile was saved with an older Antigravity state layout; use a new profile name seeded from completed Antigravity setup. The old profile and its history are kept, and you do not need to delete it to launch";

/// The profile withheld this run's history because its output was
/// incomplete ([`CommandError::ProfileOutputIncomplete`]).
pub(crate) fn output_incomplete(manifest: &ProfileManifest) -> bool {
    manifest.history_unavailable.as_deref() == Some(OUTPUT_INCOMPLETE)
}
#[derive(Debug, Clone, Default)]
pub struct ProfileRequest {
    pub name: Option<SettingsProfileName>,
    pub agent_session: Option<NativeSessionId>,
    /// See [`ProfileOwner::worker`].
    pub worker: bool,
}
impl ProfileRequest {
    pub fn parse(name: Option<&str>, id: Option<&str>) -> Result<Self, CommandError> {
        let invalid = |reason: String| CommandError::InvalidFlagValue {
            command: vec![],
            flag: "settings-profile/agent-session".into(),
            reason,
        };
        if id.is_some() && name.is_none() {
            return Err(invalid(
                "--agent-session requires --settings-profile".into(),
            ));
        }
        Ok(Self {
            name: name
                .map(SettingsProfileName::parse)
                .transpose()
                .map_err(|e| invalid(e.to_string()))?,
            agent_session: id
                .map(NativeSessionId::parse)
                .transpose()
                .map_err(|e| invalid(e.to_string()))?,
            worker: false,
        })
    }
    pub fn from_context(
        ctx: &crate::command::dispatch::BuildContext<'_>,
    ) -> Result<Self, CommandError> {
        let id = crate::command::dispatch::catalogue::CommandCatalogue::get()
            .lookup(&ctx.path())
            .and_then(|s| s.find_flag("agent-session"))
            .and_then(|_| ctx.flags.str("agent-session"));
        let request = Self::parse(ctx.flags.str("settings-profile"), id)?;
        if request.name.is_some() {
            require_frontend(ctx.caller.frontend())?;
            if !ctx.caller.profile_owner() {
                return Err(CommandError::ProfileOwnerRequired);
            }
        }
        Ok(request)
    }
}
pub fn requires_local_owner(
    flags: &crate::command::dispatch::projections::raw_args::ParsedArgs,
) -> bool {
    ["settings-profile", "agent-session", "automation"]
        .iter()
        .any(|s| flags.has_flag(s))
}
pub fn require_frontend(
    kind: crate::command::dispatch::catalogue::FrontendKind,
) -> Result<(), CommandError> {
    use crate::command::dispatch::catalogue::FrontendKind;
    match kind {
        FrontendKind::Cli
        | FrontendKind::Tui
        | FrontendKind::Daemon {
            feature: crate::data::daemon_state::FeatureName::Worker,
            listener: crate::data::daemon_state::CommandListener::Local,
        } => Ok(()),
        _ => Err(CommandError::ProfileOwnerRequired),
    }
}
type CleanupCallback = Box<dyn FnOnce(bool) -> Result<(), CommandError> + Send>;
struct CleanupCompletion(Option<CleanupCallback>);
impl CleanupCompletion {
    fn finish(mut self, confirmed: bool) -> Result<(), CommandError> {
        self.0.take().expect("profile cleanup callback")(confirmed)
    }
}
impl Drop for CleanupCompletion {
    fn drop(&mut self) {
        if let Some(callback) = self.0.take() {
            if let Err(error) = callback(false) {
                tracing::error!(%error, "abandoned profile completion requires recovery");
            }
        }
    }
}
/// Owns an entered profile until a launch hands it off. A launch that fails
/// after entering (credentials, option resolution, build) drops the guard,
/// which leaves the profile as interrupted, so a retry or restart never finds
/// it still claimed by a launch that never started.
pub struct ProfileGuard {
    profile: Option<ProfileSession>,
    runtime: Arc<dyn AgentRuntimeEngine>,
}

impl ProfileGuard {
    pub fn new(profile: Option<ProfileSession>, runtime: Arc<dyn AgentRuntimeEngine>) -> Self {
        Self { profile, runtime }
    }
    pub fn get(&self) -> Option<&ProfileSession> {
        self.profile.as_ref()
    }
    pub fn get_mut(&mut self) -> Option<&mut ProfileSession> {
        self.profile.as_mut()
    }
    /// Hand the profile to the started execution that will leave it.
    pub fn take(&mut self) -> Option<ProfileSession> {
        self.profile.take()
    }
}

impl Drop for ProfileGuard {
    fn drop(&mut self) {
        let Some(profile) = self.profile.take() else {
            return;
        };
        let runtime = self.runtime.clone();
        let leave = async move {
            if let Err(error) = profile
                .leave(
                    runtime,
                    crate::data::fs::agent_profiles::TurnStateAtExit::Interrupted,
                )
                .await
            {
                tracing::warn!(%error, "profile of a failed launch remains closing");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn(leave)),
            Err(_) => tracing::warn!(
                "profile of a failed launch could not be left outside a runtime; \
                 the next launch reconciles it"
            ),
        }
    }
}

pub struct ProfileSession {
    completion: std::sync::Mutex<Option<CleanupCompletion>>,
    lease: ProfileLease,
    manifest: ProfileManifest,
    spec: ProfileStateSpec,
    redaction: Option<crate::engine::auth::redaction::RedactionSet>,
    caller: crate::engine::auth::redaction::RedactionSet,
    redaction_key: crate::data::fs::redaction_key::RedactionKeyFile,
}
impl ProfileSession {
    pub(crate) fn on_cleanup(
        &self,
        callback: impl FnOnce(bool) -> Result<(), CommandError> + Send + 'static,
    ) {
        *self.completion.lock().expect("profile completion lock") =
            Some(CleanupCompletion(Some(Box::new(callback))));
    }

    /// Retain the launch's shared old/new values through every publication.
    pub fn bind_redaction(
        &mut self,
        redaction: crate::engine::auth::redaction::RedactionSet,
    ) -> Result<(), CommandError> {
        self.bind_run_redaction(redaction, &Default::default())
    }
    /// [`Self::bind_redaction`], and keep the set provable after a crash:
    /// `caller` holds the values in it that only came with the command.
    pub fn bind_run_redaction(
        &mut self,
        redaction: crate::engine::auth::redaction::RedactionSet,
        caller: &crate::engine::auth::redaction::RedactionSet,
    ) -> Result<(), CommandError> {
        self.manifest
            .owner
            .as_mut()
            .ok_or_else(|| CommandError::SettingsProfileBusy("profile has no owner".into()))?
            .redaction_required = true;
        self.lease.write_manifest(&self.manifest)?;
        profile_recovery::record_redaction(
            &self.lease,
            &self.redaction_key,
            self.execution_id(),
            &redaction,
            caller,
        )?;
        self.redaction = Some(redaction);
        self.caller = caller.clone();
        Ok(())
    }
    /// Keep the run's fixed Git identity (see [`ProfileOwner::git_identity`]).
    pub fn bind_git_identity(&mut self, env: &[(String, String)]) -> Result<(), CommandError> {
        if env.is_empty() {
            return Ok(());
        }
        let mut values: Vec<String> = env.iter().map(|(_, value)| value.clone()).collect();
        values.sort();
        values.dedup();
        self.manifest
            .owner
            .as_mut()
            .expect("active profile owner")
            .git_identity = values;
        self.lease.write_manifest(&self.manifest)?;
        Ok(())
    }
    /// Record that the runtime is asked for this execution's container now:
    /// from here on one can exist, or still come to exist.
    pub fn launch_attempted(&mut self) -> Result<(), CommandError> {
        self.manifest
            .owner
            .as_mut()
            .expect("active profile owner")
            .launch_attempted = true;
        self.lease.write_manifest(&self.manifest)?;
        Ok(())
    }
    pub fn execution_id(&self) -> &ExecutionId {
        &self
            .manifest
            .owner
            .as_ref()
            .expect("active profile owner")
            .execution_id
    }
    /// The full ID of the session this run resumes.
    pub fn agent_session(&self) -> Option<&NativeSessionId> {
        let owner = self.manifest.owner.as_ref()?;
        owner.agent_session.as_ref()
    }
    /// Bind the runtime's configured identity before any guest can start.
    pub fn bind_resource(&mut self, name: &str) -> Result<(), CommandError> {
        self.manifest
            .owner
            .as_mut()
            .expect("active profile owner")
            .resource_name = name.into();
        self.lease.write_manifest(&self.manifest)?;
        Ok(())
    }
    /// Immutable profile identity copied into the execution record.
    pub fn execution_binding(&self) -> crate::data::automation_records::ExecutionProfileBinding {
        crate::data::automation_records::ExecutionProfileBinding {
            repository_key: self.manifest.repository.key.clone(),
            root_sha256: self.manifest.repository.root_sha256.clone(),
            provider: self.manifest.provider.clone(),
            name: self.manifest.name.clone(),
        }
    }
    pub fn run_state(&self) -> ProfileRunState {
        ProfileRunState {
            run_dir: self.lease.run_dir(self.execution_id()),
            execution_id: self.execution_id().clone(),
        }
    }
    pub fn reject_native_identity(&mut self) -> Result<(), CommandError> {
        self.manifest
            .owner
            .as_mut()
            .expect("profile owner")
            .native_identity_rejected = true;
        self.lease.write_manifest(&self.manifest)?;
        Ok(())
    }
    /// Record that a cancelled run's runtime client was still alive at its end.
    pub fn stop_unconfirmed(&mut self) -> Result<(), CommandError> {
        self.manifest
            .owner
            .as_mut()
            .expect("profile owner")
            .stop_unconfirmed = true;
        self.lease.write_manifest(&self.manifest)?;
        Ok(())
    }
    pub fn observe_native_session(&mut self, id: NativeSessionId) -> Result<(), CommandError> {
        let owner = self.manifest.owner.as_mut().expect("active profile owner");
        if owner
            .agent_session
            .as_ref()
            .is_some_and(|expected| expected != &id)
        {
            owner.native_identity_rejected = true;
            self.lease.write_manifest(&self.manifest)?;
            return Err(CommandError::NativeSessionNotFound);
        }
        if !owner.observed_native_sessions.contains(&id) {
            owner.observed_native_sessions.push(id);
            self.lease.write_manifest(&self.manifest)?;
        }
        Ok(())
    }
    /// Closing consumes the session; a replacement cannot reactivate it later.
    /// ```compile_fail
    /// async fn closed(mut session: awman::command::commands::launch_policy::settings_profile::ProfileSession,
    ///     runtime: std::sync::Arc<dyn awman::engine::agent_runtime::AgentRuntimeEngine>,
    ///     proof: awman::command::commands::launch_policy::settings_profile::ProfileReplacementProof) {
    ///     session.leave(runtime, awman::data::fs::agent_profiles::TurnStateAtExit::Complete).await.unwrap();
    ///     session.replace_execution(proof, awman::data::ids::ExecutionId::new()).unwrap();
    /// }
    /// ```
    pub async fn leave(
        mut self,
        runtime: Arc<dyn AgentRuntimeEngine>,
        turn: TurnStateAtExit,
    ) -> Result<ProfileManifest, CommandError> {
        let completion = self
            .completion
            .get_mut()
            .expect("profile completion lock")
            .take();
        let result = self.leave_inner(runtime, turn).await;
        if let Some(completion) = completion {
            let confirmed = result
                .as_ref()
                .is_ok_and(|m| m.state.admits_writer() && !output_incomplete(m));
            completion.finish(confirmed)?;
        }
        result
    }
    async fn leave_inner(
        mut self,
        runtime: Arc<dyn AgentRuntimeEngine>,
        turn: TurnStateAtExit,
    ) -> Result<ProfileManifest, CommandError> {
        // A refused replacement can already have published and closed the old
        // run. Closing the logical command must keep that completed cleanup.
        if self.manifest.state == ProfileState::Inactive && self.manifest.owner.is_none() {
            return Ok(self.manifest);
        }

        mark_closing(
            &self.lease,
            &mut self.manifest,
            CleanupReason::Publishing,
            None,
        )?;
        reconcile_inner(
            &self.lease,
            self.manifest,
            ReconcileMode::VerifyOnly,
            runtime,
            Some(self.spec.clone()),
            turn,
            RunHistory::Live(self.redaction),
        )
        .await
    }
}
/// Enter without access to any credential; a launch uses
/// [`ProfileRecovery::enter`].
pub async fn enter(
    session: &Session,
    agent: &AgentName,
    request: &ProfileRequest,
    run: &AgentRunOptions,
    def: &AgentDefinition,
    runtime: Arc<dyn AgentRuntimeEngine>,
) -> Result<Option<ProfileSession>, CommandError> {
    ProfileRecovery::without_credentials(runtime)
        .enter(session, agent, request, run, def)
        .await
}
/// The side-effect-free refusals of [`enter`]: the agent declares a profile
/// state layout and a requested native session
/// can be resumed on this route. A launch admits these before it creates
/// anything; [`enter_sync`] checks them again.
pub fn admit(
    session: &Session,
    agent: &AgentName,
    request: &ProfileRequest,
    run: &AgentRunOptions,
    def: &AgentDefinition,
) -> Result<(), CommandError> {
    if request.name.is_none() {
        return Ok(());
    }
    if def.profile_state.is_none() {
        return Err(unsupported(agent, "agent declares no profile state layout"));
    }
    let fresh = (def.profile_state.as_ref()).is_some_and(|spec| spec.fresh_settings());
    let unreadable = (request.agent_session.as_ref()).is_some_and(|id| !uuid_prefix(id.as_str()));
    if fresh && unreadable {
        return Err(unsupported(
            agent,
            "use a lowercase session ID of the selected profile, or its first 8 or more characters",
        ));
    }
    if request.agent_session.is_some() {
        let resume_run = resume_run(request, run);
        def.resume_selector(&resume_run)?;
        def.verify_resume_flags(
            &resume_run,
            &crate::engine::agent::resolve_agent_flags(session, agent, run),
        )?;
    }
    Ok(())
}

fn resume_run(request: &ProfileRequest, run: &AgentRunOptions) -> AgentRunOptions {
    let mut resume_run = run.clone();
    resume_run.native_session = request.agent_session.clone();
    resume_run
}

/// How long a launch or a recovery waits for a profile's lock. Another one
/// that only looks at the profile holds it for a moment.
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(1);
pub(super) const LOCK_POLL: Duration = Duration::from_millis(25);

/// Blocks the thread for [`LOCK_WAIT`] at most.
fn lock_soon(layout: &ProfileLayout) -> Result<Option<ProfileLease>, CommandError> {
    let until = std::time::Instant::now() + LOCK_WAIT;
    loop {
        if let Some(lease) = layout.try_lock(Duration::ZERO)? {
            return Ok(Some(lease));
        }
        if std::time::Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(LOCK_POLL);
    }
}

pub fn enter_sync(
    session: &Session,
    agent: &AgentName,
    request: &ProfileRequest,
    run: &AgentRunOptions,
    def: &AgentDefinition,
    runtime: Arc<dyn AgentRuntimeEngine>,
) -> Result<Option<ProfileSession>, CommandError> {
    admit(session, agent, request, run, def)?;
    let (Some(name), Some(spec)) = (&request.name, &def.profile_state) else {
        return Ok(None);
    };
    let resume_run = resume_run(request, run);
    let repo = ProfileRepoBinding::from_session(session)?;
    let paths = DataPaths::from_env(session.env())?;
    let layout = ProfileLayout::new(&paths, &repo, agent, name);
    let profile_root = crate::data::fs::path_guard::canonicalize_lenient(layout.root());
    let workspace = crate::data::fs::path_guard::canonicalize_lenient(session.git_root());
    if profile_root.starts_with(&workspace) {
        return Err(unsupported(
            agent,
            "profile data home must be outside the mounted workspace",
        ));
    }
    if request.agent_session.is_some() && !layout.exists() {
        return Err(CommandError::NativeSessionNotFound);
    }
    let lease = lock_soon(&layout)?.ok_or_else(|| {
        CommandError::SettingsProfileBusy("in use by another awman process".into())
    })?;
    let mut manifest = match lease.read_manifest()? {
        Some(m) => m,
        None => {
            if request.agent_session.is_some() {
                return Err(CommandError::NativeSessionNotFound);
            }
            let mut m = ProfileManifest::new(&repo, agent, name);
            m.state_layout = spec.layout_key();
            // Seed before creating the durable profile record: malformed deny
            // policy must never publish a partially initialized generation.
            let stage = lease.begin_staging()?;
            let snapshot = match spec.seed(
                session.env().home_dir().as_ref(),
                Some(paths.home()),
                &stage,
            ) {
                Ok(s) => s,
                Err(e) => {
                    lease.remove_uninitialized()?;
                    return Err(e.into());
                }
            };
            m.current_generation = 1;
            m.history_unavailable = snapshot.history_unavailable;
            m.last_publication = Some(ProfilePublication {
                generation: 1,
                at: now(),
                status: PublicationStatus::Published,
                reason: None,
                report: Default::default(),
            });
            lease.publish(stage, &m)?;
            m
        }
    };
    if manifest.state_layout.is_empty() {
        // Schema-1 profiles from before layout identity was recorded are
        // adopted only once, under their current selected definition.
        manifest.state_layout = spec.layout_key();
        lease.write_manifest(&manifest)?;
    } else if manifest.state_layout != spec.layout_key() {
        let reason = if agent.as_str() == "antigravity" {
            ANTIGRAVITY_LAYOUT_RECOVERY
        } else {
            "profile was created for a different provider state layout; select or create a matching profile"
        };
        return Err(unsupported(agent, reason));
    }
    if manifest.native_sessions.len() >= MAX_NATIVE_SESSIONS {
        return Err(CommandError::Other(format!(
            "profile has reached its {MAX_NATIVE_SESSIONS} native-session record limit; delete this profile to start a fresh history"
        )));
    }
    if !manifest.state.admits_writer() {
        if manifest.state == ProfileState::Active {
            mark_closing(&lease, &mut manifest, CleanupReason::OwnerLost, None)?;
        }
        return Err(CommandError::SettingsProfileBusy(format!(
            "previous execution cleanup is unconfirmed ({})",
            profile_recovery::held_reason(&manifest)
        )));
    }
    lease.sweep_runs(&manifest)?;
    let agent_session = match &request.agent_session {
        Some(given) if spec.fresh_settings() => {
            Some(full_session_id(&manifest, given).map_err(|why| unsupported(agent, &why))?)
        }
        given => given.clone(),
    };
    if let Some(id) = &agent_session {
        profile_recovery::check_resumable(&manifest, id)?;
        if let Some(reason) = &manifest.history_unavailable {
            return Err(unsupported(agent, reason));
        }
        if let Some(reason) = manifest.refused_sessions.get(id.as_str()) {
            return Err(unsupported(agent, reason));
        }
        let record = manifest
            .native_sessions
            .iter()
            .find(|r| &r.id == id)
            .ok_or(CommandError::NativeSessionNotFound)?;
        if !spec
            .list_sessions(&lease.generation_tree(manifest.current_generation))?
            .contains(id)
        {
            return Err(CommandError::NativeSessionNotFound);
        }
        if run.initial_prompt.is_none()
            && !matches!(record.turn_state, TurnStateAtExit::Complete)
            && !def.resume_selector(&resume_run)?.no_auto_continue
        {
            return Err(unsupported(
                agent,
                "interrupted conversation requires an explicit follow-up task",
            ));
        }
    }
    let timeouts = session.effective_config().automation_timeouts()?;
    let runtime_endpoint = profile_recovery::current_endpoint(runtime.as_ref())?;
    let id = ExecutionId::new();
    manifest.state = ProfileState::Active;
    manifest.owner = Some(ProfileOwner {
        run_initialized: false,
        native_identity_rejected: false,
        stop_unconfirmed: false,
        launch_attempted: false,
        runtime_endpoint,
        redaction_required: false,
        execution_id: id.clone(),
        worker: request.worker,
        git_identity: vec![],
        session_id: session.id().to_string(),
        command_id: None,
        runtime: runtime.runtime_name().into(),
        resource_name: format!("awman-profile-{}", id.as_str()),
        resource_label: format!("{EXECUTION_LABEL}={}", id.as_str()),
        owner_pid: std::process::id(),
        started_at: now(),
        cancel_timeout: timeouts.cancel.as_str().into(),
        output_drain_timeout: timeouts.output_drain.as_str().into(),
        base_generation: manifest.current_generation,
        agent_session,
        observed_native_sessions: vec![],
    });
    manifest.cleanup = Some(ProfileCleanup {
        reason: CleanupReason::Running,
        since: now(),
        last_attempt: None,
        last_error: None,
    });
    lease.write_manifest(&manifest)?;
    let result = (|| {
        let dir = lease.create_run_dir(&id)?;
        spec.import(&lease.generation_tree(manifest.current_generation), &dir)
    })();
    if let Err(e) = result {
        mark_closing(
            &lease,
            &mut manifest,
            CleanupReason::SnapshotIo,
            Some(e.to_string()),
        )?;
        return Err(e.into());
    }
    manifest
        .owner
        .as_mut()
        .expect("active profile owner")
        .run_initialized = true;
    lease.write_manifest(&manifest)?;
    Ok(Some(ProfileSession {
        lease,
        manifest,
        spec: spec.clone(),
        redaction: None,
        caller: Default::default(),
        redaction_key: profile_recovery::redaction_key(session)?,
        completion: std::sync::Mutex::new(None),
    }))
}
/// A lowercase UUID, or its first 8 or more characters.
fn uuid_prefix(given: &str) -> bool {
    let rest = "00000000-0000-0000-0000-000000000000".get(given.len()..);
    given.len() >= 8
        && rest.is_some_and(|rest| {
            let id = format!("{given}{rest}");
            uuid::Uuid::parse_str(&id).is_ok_and(|parsed| parsed.to_string() == id)
        })
}
/// The one session of this profile that `given` names, whatever its state: the
/// admission that follows says why one cannot be resumed.
fn full_session_id(
    m: &ProfileManifest,
    given: &NativeSessionId,
) -> Result<NativeSessionId, String> {
    let pending = m.pending.iter().flat_map(|run| &run.native_sessions);
    let found: std::collections::BTreeSet<&str> = (m.native_sessions.iter().map(|r| &r.id))
        .chain(m.refused.iter().map(|r| &r.id))
        .chain(pending)
        .map(NativeSessionId::as_str)
        .chain(m.refused_sessions.keys().map(String::as_str))
        .filter(|id| id.starts_with(given.as_str()))
        .collect();
    let found: Vec<_> = found.into_iter().collect();
    match found[..] {
        [id] => NativeSessionId::parse(id).map_err(|e| e.to_string()),
        [] => Err(m.history_unavailable.clone().unwrap_or_else(|| {
            format!(
                "settings profile {} has no session {given}",
                m.name.as_str()
            )
        })),
        _ => Err(format!(
            "{given} names more than one session of settings profile {}: {}. Use more characters",
            m.name.as_str(),
            found.join(", ")
        )),
    }
}
/// What a finished run tells its user about the sessions it leaves.
/// `worktree` is the one the launch chose, which a resume has to name again.
pub fn exit_notices(m: &ProfileManifest, worktree: Option<&std::path::Path>) -> Vec<UserMessage> {
    let worktree = crate::command::commands::session_worktree::worktree_flag(worktree);
    const SHOWN: usize = 20;
    let Some(report) = m.last_publication.as_ref().map(|p| &p.report) else {
        return Vec::new();
    };
    let mut notices = Vec::new();
    let mut notice = |level, text| notices.push(UserMessage { level, text });
    let refused: Vec<_> = (report.refused.iter().take(SHOWN))
        .map(|(id, reason)| format!("{id}: {reason}"))
        .collect();
    if !refused.is_empty() {
        let more = match report.refused.len() - refused.len() {
            0 => String::new(),
            more => format!("\nand {more} more"),
        };
        notice(
            MessageLevel::Warning,
            format!(
                "These {} sessions were not kept. The others in settings profile {} can be resumed.\n{}{more}",
                m.provider,
                m.name.as_str(),
                refused.join("\n"),
            ),
        );
    }
    if !report.hooks.is_empty() {
        let hooks: Vec<_> = (report.hooks.iter().take(SHOWN).map(String::as_str)).collect();
        notice(
            MessageLevel::Info,
            format!(
                "{} conversations were kept without hook state. These hooks start fresh on resume: {}",
                m.provider,
                hooks.join(", ")
            ),
        );
    }
    for id in &report.kept {
        notice(
            MessageLevel::Info,
            format!(
                "To resume this conversation: awman chat {worktree}--agent {} --settings-profile {} --agent-session {id}",
                m.provider,
                m.name.as_str()
            ),
        );
    }
    notices
}
fn unsupported(agent: &AgentName, reason: &str) -> CommandError {
    EngineError::NativeResumeUnsupported {
        agent: agent.as_str().into(),
        reason: reason.into(),
    }
    .into()
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReconcileMode {
    VerifyOnly,
    StopOwned,
    /// The run was lost. Whatever its launch left is stopped and removed; a
    /// run that never got to its launch is only verified.
    RecoverLost,
    /// The run was lost, and it is only looked at: a container that is left
    /// keeps the profile held, and nothing waits for one to stop.
    VerifyLost,
}
fn mark_closing(
    lease: &ProfileLease,
    m: &mut ProfileManifest,
    reason: CleanupReason,
    error: Option<String>,
) -> Result<(), CommandError> {
    let preserve_diagnostic = m.state == ProfileState::Closing && m.cleanup.is_some();
    m.state = ProfileState::Closing;
    if preserve_diagnostic {
        if let Some(cleanup) = &mut m.cleanup {
            cleanup.last_attempt = Some(now());
        }
    } else {
        m.cleanup = Some(ProfileCleanup {
            reason,
            since: now(),
            last_attempt: Some(now()),
            last_error: error,
        });
    }
    lease.write_manifest(m)?;
    Ok(())
}
pub(super) fn inactive(m: &mut ProfileManifest) {
    m.state = ProfileState::Inactive;
    m.owner = None;
    m.cleanup = None;
}
/// Reconciliation is bounded by the saved cancellation budget. A timed-out
/// runtime operation may still finish, but durable closing state fences entry.
///
/// The run is taken for lost and its credentials cannot be resolved here: see
/// [`ProfileRecovery`] for the recovery that can.
pub async fn reconcile(
    lease: &ProfileLease,
    m: ProfileManifest,
    mode: ReconcileMode,
    runtime: Arc<dyn AgentRuntimeEngine>,
    spec: &ProfileStateSpec,
    turn: TurnStateAtExit,
) -> Result<ProfileManifest, CommandError> {
    let history = RunHistory::Recovered(None, Unproven::Keep);
    reconcile_inner(lease, m, mode, runtime, Some(spec.clone()), turn, history).await
}

/// Close an owned run when its provider definition has been removed or made
/// unavailable. Liveness and cleanup do not need the export layout; retain the
/// last complete generation and discard the private run tree after the writer
/// is confirmed gone.
pub async fn reconcile_retaining_previous(
    lease: &ProfileLease,
    m: ProfileManifest,
    mode: ReconcileMode,
    runtime: Arc<dyn AgentRuntimeEngine>,
) -> Result<ProfileManifest, CommandError> {
    let turn = TurnStateAtExit::Unknown;
    let history = RunHistory::Recovered(None, Unproven::Keep);
    reconcile_inner(lease, m, mode, runtime, None, turn, history).await
}

/// `history` is a lost run's unless the caller still holds its redaction set.
pub(super) async fn reconcile_inner(
    lease: &ProfileLease,
    mut m: ProfileManifest,
    mode: ReconcileMode,
    runtime: Arc<dyn AgentRuntimeEngine>,
    spec: Option<ProfileStateSpec>,
    turn: TurnStateAtExit,
    history: RunHistory,
) -> Result<ProfileManifest, CommandError> {
    if m.state.admits_writer() {
        return Ok(m);
    }
    let owner = m
        .owner
        .clone()
        .ok_or_else(|| CommandError::Other("profile owner absent".into()))?;
    let mut budget = owner
        .cancel_timeout
        .parse::<crate::data::config::units::DurationStr>()
        .map_err(CommandError::Other)?
        .to_duration();
    if mode == ReconcileMode::VerifyLost {
        budget = budget.min(profile_recovery::LOOK_BUDGET);
    }
    let deadline = Instant::now() + budget;
    let owner_probe = owner.clone();
    // Whatever a lost launch left has to go before its absence proves anything.
    let lost = matches!(mode, ReconcileMode::RecoverLost | ReconcileMode::VerifyLost);
    let lost_launch = lost && owner.launch_attempted;
    // Set once a lookup has seen this execution's container.
    let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw = seen.clone();
    let launch_cli = runtime.launch_cli();
    let look = move || -> Result<bool, EngineError> {
        if runtime.runtime_name() != owner_probe.runtime {
            return Err(EngineError::Config(
                "recorded profile runtime is unavailable".into(),
            ));
        }
        runtime.availability()?;
        profile_recovery::verify_endpoint(runtime.as_ref(), &owner_probe)?;
        if lost_launch {
            return profile_recovery::remove_lost_container(
                runtime.as_ref(),
                &owner_probe,
                deadline,
                mode == ReconcileMode::RecoverLost,
                || saw.store(true, std::sync::atomic::Ordering::SeqCst),
            );
        }
        let running = runtime.list_running_all()?;
        let stopped = runtime.list_stopped()?;
        let resources = running.iter().chain(stopped.iter()).collect::<Vec<_>>();
        let mut found = None;
        let mut same_name_without_label = false;
        // A resource that vanished after its listing is skipped: another
        // execution's container, removed on exit, says nothing about this one.
        let label_of = |handle: &crate::engine::agent_runtime::AgentHandle| match runtime
            .resource_label(handle, EXECUTION_LABEL)
        {
            Ok(label) => Ok(Some(label)),
            Err(EngineError::AgentNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        };
        for handle in &resources {
            let Some(label) = label_of(handle)? else {
                continue;
            };
            if label.as_deref() == Some(owner_probe.execution_id.as_str()) {
                if found.is_some() {
                    return Ok(false);
                }
                found = Some(*handle);
                saw.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if handle.name == owner_probe.resource_name && label.is_none() {
                same_name_without_label = true;
            }
        }
        if let Some(handle) = found {
            let mut stop_error = None;
            if running.iter().any(|h| h.id == handle.id) {
                if mode != ReconcileMode::StopOwned {
                    return Ok(false);
                }
                stop_error = runtime
                    .stop(handle, &StopRequest::graceful())
                    .and_then(StopOutcome::into_result)
                    .err();
            }
            // Stopping can race automatic cleanup or name reuse. Re-resolve
            // both generation and execution ownership before deleting anything.
            let running_now = runtime.list_running_all()?;
            let stopped_now = runtime.list_stopped()?;
            let listed = running_now
                .iter()
                .chain(stopped_now.iter())
                .find(|h| h.id == handle.id);
            let current = match listed {
                Some(listed) => label_of(listed)?.map(|label| (listed, label)),
                None => None,
            };
            if let Some((current, label)) = current {
                if current.started_at != handle.started_at || current.name != handle.name {
                    return Ok(false);
                }
                if label.as_deref() != Some(owner_probe.execution_id.as_str()) {
                    return Ok(false);
                }
                if let Some(error) = stop_error {
                    return Err(error);
                }
                if running_now.iter().any(|h| h.id == current.id) {
                    return Ok(false);
                }
                let removed =
                    runtime.remove_agent_checked(current, owner_probe.execution_id.as_str());
                // An already absent instance is success only when a fresh
                // enumeration proves that the owned execution has gone.
                let remaining_running = runtime.list_running_all()?;
                let remaining_stopped = runtime.list_stopped()?;
                for remaining in remaining_running.iter().chain(remaining_stopped.iter()) {
                    let Some(label) = label_of(remaining)? else {
                        continue;
                    };
                    if label.as_deref() == Some(owner_probe.execution_id.as_str())
                        || (remaining.name == owner_probe.resource_name && label.is_none())
                    {
                        removed?;
                        return Ok(false);
                    }
                }
            } else {
                // Absence of the old id alone is insufficient if ownership
                // moved to another resource while stop was in progress.
                for remaining in running_now.iter().chain(stopped_now.iter()) {
                    let Some(label) = label_of(remaining)? else {
                        continue;
                    };
                    if label.as_deref() == Some(owner_probe.execution_id.as_str())
                        || (remaining.name == owner_probe.resource_name && label.is_none())
                    {
                        return Ok(false);
                    }
                }
            }
        }
        if same_name_without_label {
            // The expected name exists but the runtime cannot tell us which
            // execution owns it. Preserve the profile until that is resolved.
            return Ok(false);
        }
        if mode == ReconcileMode::StopOwned || owner_probe.native_identity_rejected {
            // A run stopped in its first moments can leave a container that is
            // created but not started. Docker's listings omit it and it may
            // still start, so look it up by its configured name as well.
            let configured = crate::engine::agent_runtime::AgentHandle {
                id: owner_probe.resource_name.clone(),
                name: owner_probe.resource_name.clone(),
                image_tag: String::new(),
                started_at: awman_time::Utc::now(),
            };
            let ours = |label: &Option<String>| {
                label.as_deref() == Some(owner_probe.execution_id.as_str())
            };
            let mut label = label_of(&configured)?;
            if label.as_ref().is_some_and(ours) {
                saw.store(true, std::sync::atomic::Ordering::SeqCst);
                if mode == ReconcileMode::StopOwned {
                    runtime
                        .stop(&configured, &StopRequest::graceful())?
                        .into_result()?;
                    label = label_of(&configured)?;
                }
            }
            if label.is_some_and(|label| label.is_none() || ours(&label)) {
                return Ok(false);
            }
        }
        // list_running_all/list_stopped completed successfully and no resource
        // carries this execution label, so the recorded execution is gone even
        // if the backend's resource name differs from the preview name.
        Ok(true)
    };
    let client = (owner.launch_attempted && mode != ReconcileMode::VerifyOnly).then(|| {
        let client = LaunchClient::of(owner.resource_name.as_str());
        match launch_cli {
            Some(cli) => client.run_by(cli),
            None => client,
        }
    });
    let operation = tokio::task::spawn_blocking(move || match client {
        Some(client) => profile_recovery::confirm_gone(deadline, |by| client.end(by), look),
        None => look(),
    });
    let checked = tokio::time::timeout(budget, operation).await;
    if seen.load(std::sync::atomic::Ordering::SeqCst) {
        // An execution creates one container, so from now on its absence
        // proves that it is gone.
        if let Some(owner) = &mut m.owner {
            owner.stop_unconfirmed = false;
        }
    }
    match checked {
        Ok(Ok(Ok(true))) => {}
        Ok(Ok(Ok(false))) => {
            mark_closing(
                lease,
                &mut m,
                CleanupReason::LivenessUnknown,
                Some("execution still running".into()),
            )?;
            return Ok(m);
        }
        Ok(Ok(Err(e))) => {
            mark_closing(
                lease,
                &mut m,
                CleanupReason::RuntimeUnavailable,
                Some(e.to_string()),
            )?;
            return Ok(m);
        }
        _ => {
            mark_closing(lease, &mut m, CleanupReason::CleanupTimeout, None)?;
            return Ok(m);
        }
    }
    if Instant::now() > deadline {
        mark_closing(lease, &mut m, CleanupReason::CleanupTimeout, None)?;
        return Ok(m);
    }
    let stop_unconfirmed = m.owner.as_ref().is_some_and(|owner| owner.stop_unconfirmed);
    let only_looked = mode != ReconcileMode::StopOwned && !lost_launch;
    if only_looked && owner.native_identity_rejected && stop_unconfirmed {
        // Finding no container proves nothing here: the client that creates it
        // outlived the cancellation, and no lookup has seen the container yet.
        // Only an explicit close releases this.
        mark_closing(
            lease,
            &mut m,
            CleanupReason::LivenessUnknown,
            Some("the cancelled run was not confirmed stopped".into()),
        )?;
        return Ok(m);
    }
    let run = lease.run_dir(&owner.execution_id);
    // publish() commits the next complete generation while the owner remains
    // closing. A crash after that commit must finish cleanup without exporting
    // the run tree a second time.
    if m.current_generation > owner.base_generation {
        lease.remove_run_dir(&owner.execution_id)?;
        inactive(&mut m);
        lease.write_manifest(&m)?;
        lease.prune_generations(&[m.current_generation, m.current_generation.saturating_sub(1)])?;
        return Ok(m);
    }
    if !run.exists() {
        // An interrupted removal left the rest of the copy, or its hashes.
        lease.remove_run_dir(&owner.execution_id)?;
        inactive(&mut m);
        lease.write_manifest(&m)?;
        return Ok(m);
    }
    // Nothing here may be published: the import never finished, or the agent
    // never confirmed the conversation it was asked to resume.
    let discarded = if !owner.run_initialized {
        Some("private run initialization was interrupted")
    } else if owner.native_identity_rejected {
        Some("provider did not confirm the requested conversation")
    } else {
        None
    };
    if let Some(reason) = discarded {
        lease.remove_run_dir(&owner.execution_id)?;
        m.last_publication = Some(ProfilePublication {
            generation: m.current_generation,
            at: now(),
            status: PublicationStatus::RetainedPrevious,
            reason: Some(reason.into()),
            report: Default::default(),
        });
        inactive(&mut m);
        lease.write_manifest(&m)?;
        return Ok(m);
    }
    let (redaction, output_incomplete) = match (history, &spec) {
        (RunHistory::Live(redaction), _) => {
            let incomplete =
                owner.redaction_required && redaction.as_ref().is_none_or(|r| r.is_retired());
            (redaction, incomplete)
        }
        (RunHistory::Recovered(..), None) => (None, false),
        (RunHistory::Recovered(lost, unproven), Some(spec)) => {
            let lost = lost.as_deref();
            let unproven = match mode {
                ReconcileMode::StopOwned => Unproven::Refuse,
                _ => unproven,
            };
            match profile_recovery::settle(lost, lease, &mut m, &owner, spec, unproven).await? {
                // A lost run is only ever exported through its proven set.
                Some(proven) => (Some(proven), false),
                None => return Ok(m),
            }
        }
    };
    let spec = spec.filter(|_| !output_incomplete);
    let Some(spec) = spec else {
        lease.remove_run_dir(&owner.execution_id)?;
        m.last_publication = Some(ProfilePublication {
            generation: m.current_generation,
            at: now(),
            status: PublicationStatus::RetainedPrevious,
            reason: Some(
                "provider profile layout is unavailable; previous generation retained".into(),
            ),
            report: Default::default(),
        });
        if output_incomplete {
            m.history_unavailable = Some(OUTPUT_INCOMPLETE.into());
            if let Some(publication) = &mut m.last_publication {
                publication.reason = Some(OUTPUT_INCOMPLETE.into());
            }
        }
        inactive(&mut m);
        lease.write_manifest(&m)?;
        return Ok(m);
    };
    let history_only = spec.identity == crate::engine::agent::profile_state::HistoryIdentity::Aw;
    let purged = spec.purge_excluded(&run, redaction.as_ref());
    // An aw run tree holds approvals. If it cannot be reduced, it is discarded
    // below like a rejected export, never left behind in a closing profile.
    let (mut report, unreducible) = match purged {
        Err(error) if history_only => (Default::default(), Some(error)),
        purged => (purged?, None),
    };
    mark_closing(lease, &mut m, CleanupReason::Publishing, None)?;
    let stage = lease.begin_staging()?;
    let export_spec = spec.clone();
    let export_run = run.clone();
    let export_stage = stage.clone();
    let export_redaction = redaction.clone();
    let mut exported = tokio::task::spawn_blocking(move || {
        export_spec.export_redacted(&export_run, &export_stage, export_redaction.as_ref())
    })
    .await
    .map_err(|e| CommandError::Other(format!("profile export worker failed: {e}")))?;
    if let Some(error) = unreducible {
        exported = Err(error);
    } else if mode == ReconcileMode::StopOwned && exported.is_err() {
        let retry_stage = lease.begin_staging()?;
        let retry_spec = spec.clone();
        let retry_run = run.clone();
        let retry_redaction = redaction.clone();
        exported = tokio::task::spawn_blocking(move || {
            retry_spec.export_redacted(&retry_run, &retry_stage, retry_redaction.as_ref())
        })
        .await
        .map_err(|e| CommandError::Other(format!("profile export worker failed: {e}")))?;
    }
    // The stopped aw tree contains approvals and arbitrary component state.
    // On rejection only the previous generation can be used for recovery.
    if history_only && exported.is_err() {
        lease.remove_run_dir(&owner.execution_id)?;
        crate::data::fs::agent_profiles::remove_tree(&stage)?;
    }
    match exported {
        Ok(snapshot) => {
            // Recorded only with the generation that omits them: a rejected
            // export keeps the previous one and every session in it.
            report.refused.extend(snapshot.report.refused);
            report.hooks.extend(snapshot.report.hooks);
            let generation = m.current_generation + 1;
            let mut records = Vec::new();
            for id in snapshot.sessions {
                if id.as_str().starts_with('-') && !spec.allow_leading_dash {
                    continue;
                }
                let previous = m.native_sessions.iter().find(|r| r.id == id);
                if let Some(previous) = previous.filter(|_| {
                    owner.agent_session.as_ref() != Some(&id)
                        && !owner.observed_native_sessions.contains(&id)
                }) {
                    let mut previous = previous.clone();
                    previous.last_generation = generation;
                    records.push(previous);
                    continue;
                }
                records.push(NativeSessionRecord {
                    id,
                    first_generation: previous.map_or(generation, |r| r.first_generation),
                    last_generation: generation,
                    created_at: previous.map_or_else(now, |r| r.created_at.clone()),
                    last_used_at: now(),
                    execution_id: owner.execution_id.clone(),
                    turn_state: turn.clone(),
                });
            }
            if records.len() > MAX_NATIVE_SESSIONS {
                mark_closing(
                    lease,
                    &mut m,
                    CleanupReason::SnapshotRejected,
                    Some("native session record budget exceeded".into()),
                )?;
                return Ok(m);
            }
            let kept: Vec<_> = records.iter().map(|record| record.id.clone()).collect();
            profile_recovery::record_refused(&mut m, &report, &kept);
            if history_only {
                let ran = |r: &&NativeSessionRecord| r.execution_id == owner.execution_id;
                report.kept = records.iter().filter(ran).map(|r| r.id.clone()).collect();
            }
            m.native_sessions = records;
            m.current_generation = generation;
            m.history_unavailable = snapshot.history_unavailable;
            m.last_publication = Some(ProfilePublication {
                generation,
                at: now(),
                status: PublicationStatus::Published,
                reason: report.refused.values().next().cloned(),
                report,
            });
            // Cleanup is committed before inactive. If this crashes, next
            // reconciliation sees no run tree and safely finishes this step.
            let mut pending = m.clone();
            pending.state = ProfileState::Closing;
            if history_only {
                lease.remove_run_dir(&owner.execution_id)?;
            }
            lease.publish(stage, &pending)?;
            lease.remove_run_dir(&owner.execution_id)?;
            inactive(&mut m);
            lease.write_manifest(&m)?;
            lease.prune_generations(&[generation, generation.saturating_sub(1)])?;
        }
        Err(e) => {
            let io = snapshot_io(&e);
            let hopeless = lost && !io;
            if mode == ReconcileMode::StopOwned || hopeless {
                // Explicit close acknowledges discarding an unpublishable run.
                // A lost run's tree can never change into a publishable one.
                lease.remove_run_dir(&owner.execution_id)?;
                m.last_publication = Some(ProfilePublication {
                    generation: m.current_generation,
                    at: now(),
                    status: PublicationStatus::RetainedPrevious,
                    reason: Some(
                        "snapshot rejected; previous consistent generation retained".into(),
                    ),
                    report: Default::default(),
                });
                inactive(&mut m);
                lease.write_manifest(&m)?;
            } else {
                mark_closing(
                    lease,
                    &mut m,
                    if io {
                        CleanupReason::SnapshotIo
                    } else {
                        CleanupReason::SnapshotRejected
                    },
                    Some(e.to_string()),
                )?;
            }
        }
    }
    Ok(m)
}

/// [`ProfileRecovery::reconcile_repository`] without access to any credential.
pub async fn reconcile_repository(
    session: &Session,
    runtime: Arc<dyn AgentRuntimeEngine>,
) -> Result<(), CommandError> {
    ProfileRecovery::without_credentials(runtime)
        .reconcile_repository(session)
        .await
}

fn snapshot_io(error: &EngineError) -> bool {
    match error {
        EngineError::Io { source, .. } => !is_unsafe_path_error(source),
        _ => false,
    }
}

/// A refused path (symlink, non-directory, invalid name) rather than real I/O.
#[cfg(unix)]
fn is_unsafe_path_error(source: &std::io::Error) -> bool {
    matches!(
        source.raw_os_error(),
        Some(libc::ELOOP | libc::ENOTDIR | libc::EINVAL)
    )
}

/// Windows has no `ELOOP`; match the portable kinds for the other two.
#[cfg(not(unix))]
fn is_unsafe_path_error(source: &std::io::Error) -> bool {
    matches!(
        source.kind(),
        std::io::ErrorKind::NotADirectory | std::io::ErrorKind::InvalidInput
    )
}

/// Reopen the recorded runtime when the user's current default changed.
/// Construction failure is reconciled truthfully as runtime_unavailable.
pub fn recorded_runtime(
    session: &Session,
    m: &ProfileManifest,
    current: Arc<dyn AgentRuntimeEngine>,
) -> Arc<dyn AgentRuntimeEngine> {
    let Some(owner) = &m.owner else {
        return current;
    };
    if owner.runtime == current.runtime_name() {
        return current;
    }
    use crate::data::config::runtime::RuntimeSelection;
    let kind = match owner.runtime.as_str() {
        "docker" => RuntimeSelection::Docker,
        "apple-containers" => RuntimeSelection::AppleContainers,
        "builtin" => RuntimeSelection::BuiltinExperimental,
        _ => return current,
    };
    let mut file = session.effective_config().config().clone();
    file.runtime.get_or_insert_with(Default::default).kind = Some(kind);
    crate::data::config::effective::EffectiveConfig::from_files(
        file,
        Default::default(),
        Default::default(),
        session.env().clone(),
    )
    .ok()
    .and_then(|c| crate::engine::agent_runtime::detect_effective(&c).ok())
    .map(|r| r as Arc<dyn AgentRuntimeEngine>)
    .unwrap_or(current)
}

/// Sanitized intermediate publication while retaining the same profile OS lease.
/// This is a profile proof, not permission to launch or acknowledge credentials.
pub struct ProfileReplacementProof {
    owner: ProfileOwner,
    native: NativeSessionId,
    generation: u64,
    profile: SettingsProfileName,
    repository: String,
}
impl ProfileReplacementProof {
    pub fn native_session_id(&self) -> &NativeSessionId {
        &self.native
    }
}
impl ProfileSession {
    /// Called by ExecutionController's launch factory after its old writer,
    /// private services and output readers are stopped. No stop/restart loop
    /// lives here; reconciliation verifies ownership and publishes history.
    pub async fn quiesce_for_replacement(
        &mut self,
        runtime: Arc<dyn AgentRuntimeEngine>,
        native: NativeSessionId,
        turn: TurnStateAtExit,
        no_auto_continue_verified: bool,
    ) -> Result<ProfileReplacementProof, CommandError> {
        if !no_auto_continue_verified {
            return Err(unsupported(
                &AgentName::new(&self.manifest.provider)?,
                "no-auto-continue resume is unconfirmed",
            ));
        }
        let mut owner = self.manifest.owner.clone().ok_or_else(|| {
            CommandError::SettingsProfileBusy("profile has no active owner".into())
        })?;
        if owner.native_identity_rejected
            || owner.agent_session.as_ref().is_some_and(|id| id != &native)
        {
            return Err(CommandError::NativeSessionNotFound);
        }
        if !owner.observed_native_sessions.contains(&native) {
            owner.observed_native_sessions.push(native.clone());
        }
        // Credential replacement always requires the retained command set,
        // including when a future factory forgot to bind it before quiescing.
        owner.redaction_required = true;
        self.manifest.owner = Some(owner.clone());
        mark_closing(
            &self.lease,
            &mut self.manifest,
            CleanupReason::Publishing,
            None,
        )?;
        let published = reconcile_inner(
            &self.lease,
            self.manifest.clone(),
            ReconcileMode::VerifyOnly,
            runtime,
            Some(self.spec.clone()),
            turn,
            RunHistory::Live(self.redaction.clone()),
        )
        .await?;
        self.manifest = published;
        if self.manifest.state != ProfileState::Inactive
            || self.manifest.history_unavailable.is_some()
            || !self
                .manifest
                .last_publication
                .as_ref()
                .is_some_and(|p| matches!(p.status, PublicationStatus::Published))
        {
            return Err(CommandError::SettingsProfileBusy(
                "replacement history or cleanup is unconfirmed".into(),
            ));
        }
        if !self.manifest.native_sessions.iter().any(|s| s.id == native) {
            return Err(CommandError::NativeSessionNotFound);
        }
        Ok(ProfileReplacementProof {
            owner,
            native,
            generation: self.manifest.current_generation,
            profile: self.manifest.name.clone(),
            repository: self.manifest.repository.key.clone(),
        })
    }
    /// Consume one intermediate publication and reserve a fresh private tree.
    /// The lease is never left/re-entered and the original prompt is absent.
    pub fn replace_execution(
        &mut self,
        proof: ProfileReplacementProof,
        new_id: ExecutionId,
    ) -> Result<ProfileRunState, CommandError> {
        if self.manifest.state != ProfileState::Inactive
            || self.manifest.owner.is_some()
            || self.manifest.current_generation != proof.generation
            || self.manifest.name != proof.profile
            || self.manifest.repository.key != proof.repository
            || new_id == proof.owner.execution_id
        {
            return Err(CommandError::SettingsProfileBusy(
                "stale profile replacement proof".into(),
            ));
        }
        if !self
            .spec
            .list_sessions(&self.lease.generation_tree(proof.generation))?
            .contains(&proof.native)
        {
            return Err(CommandError::NativeSessionNotFound);
        }
        let mut owner = proof.owner;
        owner.execution_id = new_id.clone();
        owner.agent_session = Some(proof.native);
        owner.observed_native_sessions.clear();
        owner.base_generation = proof.generation;
        owner.run_initialized = false;
        owner.native_identity_rejected = false;
        owner.launch_attempted = false;
        owner.started_at = now();
        owner.resource_name = format!("awman-profile-{}", new_id.as_str());
        owner.resource_label = format!("{EXECUTION_LABEL}={}", new_id.as_str());
        self.manifest.owner = Some(owner);
        self.manifest.state = ProfileState::Active;
        self.manifest.cleanup = Some(ProfileCleanup {
            reason: CleanupReason::Running,
            since: now(),
            last_attempt: None,
            last_error: None,
        });
        self.lease.write_manifest(&self.manifest)?;
        let result = (|| {
            let dir = self.lease.create_run_dir(&new_id)?;
            if let Some(set) = &self.redaction {
                let (lease, key) = (&self.lease, &self.redaction_key);
                profile_recovery::record_redaction(lease, key, &new_id, set, &self.caller)
                    .map_err(|e| EngineError::Other(e.to_string()))?;
            }
            self.spec
                .import(&self.lease.generation_tree(proof.generation), &dir)
        })();
        if let Err(error) = result {
            mark_closing(
                &self.lease,
                &mut self.manifest,
                CleanupReason::SnapshotIo,
                Some("replacement import failed".into()),
            )?;
            return Err(error.into());
        }
        self.manifest
            .owner
            .as_mut()
            .expect("replacement owner")
            .run_initialized = true;
        self.lease.write_manifest(&self.manifest)?;
        Ok(self.run_state())
    }
}
