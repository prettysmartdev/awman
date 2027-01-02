//! What becomes of a settings profile whose run was lost.
//!
//! The run's private copy holds history that was never redacted. It may only
//! be published through the run's own redaction set, which was lost with the
//! process. [`ProfileRecovery`] resolves the same credentials again and
//! compares them with the run's stored keyed hashes
//! ([`redaction_proof`](crate::engine::auth::redaction_proof)):
//!
//! - every value is known again: the history is redacted and published, and
//!   its conversation can be resumed;
//! - only values are missing that the caller sent with the command: the
//!   private copy waits, for [`SECRETS_WAIT`] at most, for a command that
//!   resumes the conversation and sends them again;
//! - anything else changed or is missing: nothing is published, the private
//!   copy goes, and the conversation is refused with `credentials_changed`.
//!
//! That last answer is final, so not every process may give it: another awman
//! with another environment knows nothing about the run's credentials. A run
//! of the daemon's worker is judged by the daemon ([`ProfileOwner::worker`]),
//! and any run by a command that resumes its conversation and by `agents
//! profile close`. Everyone else publishes what it can prove and otherwise
//! leaves the history waiting ([`Unproven`]).
//!
//! Earlier conversations of the profile stay usable in every case.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use awman_time::{DateTime, Utc};

use super::settings_profile::{self, inactive, ProfileRequest, ProfileSession, ReconcileMode};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::agent_failure::CREDENTIALS_CHANGED;
use crate::data::fs::agent_profiles::*;
use crate::data::fs::redaction_key::RedactionKeyFile;
use crate::data::fs::DataPaths;
use crate::data::ids::ExecutionId;
use crate::data::session::{AgentName, Session};
use crate::data::settings_profile::{NativeSessionId, SettingsProfileName};
use crate::engine::agent::profile_state::{HistoryIdentity, ProfileStateSpec};
use crate::engine::agent::{AgentDefinition, AgentRunOptions};
use crate::engine::agent_runtime::{AgentHandle, AgentRuntimeEngine, StopRequest};
use crate::engine::auth::redaction::RedactionSet;
use crate::engine::auth::redaction_proof::{RedactionProof, RunDigest, RunLedger};
use crate::engine::error::EngineError;

/// How long an interrupted run's private copy waits for its command secrets.
pub const SECRETS_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
/// What a look at a lost run's container may take. A command is waiting.
pub(super) const LOOK_BUDGET: Duration = Duration::from_secs(5);
/// A profile keeps at most this many waiting copies; the oldest goes first.
const MAX_PENDING: usize = 16;

/// Why the last run published nothing while its history waits.
const AWAITING_SECRETS: &str = "awaiting_secrets";
const AWAITING_CREDENTIALS: &str = "awaiting_credentials";
const SEND_SECRETS: &str = "its command was sent with secrets that only the caller has; \
send the same secrets with this command";
const UNREADABLE: &str = "the agent's login cannot be read now; \
make it readable and try again";
const CHANGED: &str = "a credential that it used changed or is missing";

/// Where the secret values of a run can be found again.
pub trait RunCredentials: Send + Sync {
    /// Values that this host resolves by itself: the environment that `env()`
    /// overlays read, the agent's own credential and the configured fixed Git
    /// identity.
    fn host(&self, session: &Session, agent: &AgentName) -> RedactionSet;
    /// The agent's login exists and cannot be read now, for example because a
    /// keychain is locked. That says nothing about whether it changed.
    fn login_unreadable(&self, _: &AgentName) -> bool {
        false
    }
    /// Values that a caller sent with the command that runs now, or with its
    /// session.
    fn caller(&self, session: &Session) -> RedactionSet;
    /// Whether the command that runs now itself came with secrets. A session's
    /// Git credential is there for every command and answers nothing.
    fn command_brought_secrets(&self) -> bool {
        false
    }
    /// See [`ProfileOwner::worker`].
    fn for_worker_command(&self) -> bool {
        false
    }
}

struct NoCredentials;
impl RunCredentials for NoCredentials {
    fn host(&self, _: &Session, _: &AgentName) -> RedactionSet {
        RedactionSet::new()
    }
    fn caller(&self, _: &Session) -> RedactionSet {
        RedactionSet::new()
    }
}

struct EngineCredentials(Engines);
impl RunCredentials for EngineCredentials {
    fn host(&self, session: &Session, agent: &AgentName) -> RedactionSet {
        use crate::command::commands::workflow_prerequisites as prerequisites;
        let set = RedactionSet::new();
        let overlay = crate::data::config::env::daemon_overlay_snapshot();
        let names = session.env().var_names().into_iter().map(str::to_owned);
        for name in names.chain(overlay.names()) {
            if let Some(value) = session.env().host_payload(&name) {
                set.add(crate::data::secret::SecretString::new(value));
            }
        }
        let resolved = self
            .0
            .agent_engine
            .resolve_definition(session, agent)
            .and_then(|definition| {
                self.0
                    .auth_engine
                    .credential_values(session, agent, &definition)
            });
        match resolved {
            Ok(values) => values.into_iter().for_each(|value| set.add(value)),
            Err(error) => {
                tracing::warn!(%agent, %error, "the credential of a lost run could not be resolved again")
            }
        }
        let policy = prerequisites::policy_for(session, &Default::default(), None);
        if let Some(identity) = prerequisites::granted_fixed_identity(&policy) {
            for (_, value) in crate::engine::overlay::prerequisite_grants::identity_env(&identity) {
                set.add(crate::data::secret::SecretString::new(value));
            }
        }
        set
    }
    fn login_unreadable(&self, agent: &AgentName) -> bool {
        use crate::engine::auth::credential::CredentialReadError as Unread;
        let status = self.0.auth_engine.list_agent_credentials(agent);
        let error = status.ok().and_then(|status| status.read_error);
        matches!(error, Some(Unread::Malformed | Unread::Unavailable(_)))
    }
    fn caller(&self, session: &Session) -> RedactionSet {
        caller_values(&self.0, session)
    }
    fn command_brought_secrets(&self) -> bool {
        self.0
            .command_secrets()
            .is_some_and(|secrets| secrets.values().next().is_some())
    }
    fn for_worker_command(&self) -> bool {
        self.0.ephemeral_secrets.for_worker_command()
    }
}

/// The values that came with the running command or with its session.
pub(crate) fn caller_values(engines: &Engines, session: &Session) -> RedactionSet {
    let set = RedactionSet::new();
    if let Some(secrets) = engines.command_secrets() {
        for value in secrets.values() {
            set.add(value.clone());
        }
    }
    let secrets = &engines.ephemeral_secrets;
    secrets.register_session_redaction(&session.id().to_string(), &set);
    secrets.register_current_git_redaction(&set);
    set
}

/// The history that a closing profile may publish.
pub(super) enum RunHistory {
    /// The run ended in this process, with the set it was bound to. `None`
    /// when no container was ever built for it.
    Live(Option<RedactionSet>),
    /// The run was lost, so its set has to be proven. `None` when no
    /// credential can be resolved to prove it with.
    Recovered(Option<Box<LostHistory>>, Unproven),
}

/// What becomes of a lost history that this process cannot prove.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unproven {
    /// It waits: another process may know what this one does not.
    Keep,
    /// The daemon that ran it asks. Only its caller's secrets can be missing;
    /// anything else has changed for good.
    AskCaller,
    /// Nobody will ask for it any more.
    Refuse,
}

#[derive(Clone)]
pub(super) struct LostHistory {
    key: RedactionKeyFile,
    session: Session,
    agent: AgentName,
    credentials: Arc<dyn RunCredentials>,
    /// What `credentials` offers, resolved once for all runs of a profile.
    resolved: Arc<OnceLock<(RedactionSet, RedactionSet)>>,
}

impl LostHistory {
    /// The proof for the run that `execution` names. The credentials are only
    /// resolved when the run was given any.
    async fn check(
        &self,
        lease: &ProfileLease,
        execution: &ExecutionId,
        git_identity: &[String],
    ) -> Result<RedactionProof, CommandError> {
        if !lease.run_dir(execution).exists() {
            // Its removal was interrupted: nothing is left to publish.
            return Ok(RedactionProof::Changed);
        }
        let unreadable = |error| {
            tracing::warn!(%execution, %error, "a lost run's redaction record proves nothing");
            None
        };
        let record = lease
            .read_redaction_record(execution)
            .unwrap_or_else(unreadable);
        let digest = RunDigest::for_lost_run(&self.key, execution).unwrap_or_else(|error| {
            tracing::warn!(%execution, %error, "the redaction key cannot be read");
            None
        });
        let (Some(record), Some(digest)) = (record, digest) else {
            return Ok(RedactionProof::Changed);
        };
        let lost = self.clone();
        let identity = RedactionSet::new();
        for value in git_identity {
            identity.add(crate::data::secret::SecretString::new(value.clone()));
        }
        tokio::task::spawn_blocking(move || {
            if record.values.is_empty() {
                return RedactionProof::check(Some(&digest), Some(&record), &[]);
            }
            let (host, caller) = lost.resolved.get_or_init(|| {
                (
                    lost.credentials.host(&lost.session, &lost.agent),
                    lost.credentials.caller(&lost.session),
                )
            });
            RedactionProof::check(Some(&digest), Some(&record), &[host, caller, &identity])
        })
        .await
        .map_err(|e| CommandError::Other(format!("credential comparison worker failed: {e}")))
    }
}

impl LostHistory {
    /// Whether a proof that failed may still succeed: a login that cannot be
    /// read now has not changed.
    async fn undecided(&self, lease: &ProfileLease, execution: &ExecutionId) -> bool {
        let lost = self.clone();
        lease.run_dir(execution).exists()
            && tokio::task::spawn_blocking(move || lost.credentials.login_unreadable(&lost.agent))
                .await
                .unwrap_or(false)
    }
}

/// Decide about a lost run whose container is gone. `Some` is its proven set;
/// `None` means that nothing is published and that the profile is free.
pub(super) async fn settle(
    lost: Option<&LostHistory>,
    lease: &ProfileLease,
    m: &mut ProfileManifest,
    owner: &ProfileOwner,
    spec: &ProfileStateSpec,
    unproven: Unproven,
) -> Result<Option<RedactionSet>, CommandError> {
    let proof = if owner.redaction_required {
        match lost {
            Some(lost) => {
                lost.check(lease, &owner.execution_id, &owner.git_identity)
                    .await?
            }
            None => RedactionProof::Changed,
        }
    } else if owner.launch_attempted {
        RedactionProof::Changed
    } else {
        // No container was built, so nothing was given to an agent.
        RedactionProof::Proven(RedactionSet::new())
    };
    // Without hashes nobody can ever prove it: a run of an older awman, or one
    // whose record could not be written. Its private copy does not wait.
    let recorded = matches!(
        lease.read_redaction_record(&owner.execution_id),
        Ok(Some(_))
    );
    let mut wait = match (&proof, unproven) {
        (RedactionProof::AwaitingCaller, Unproven::Keep) => Some(AWAITING_SECRETS),
        // A conversation that nobody can name is never resumed.
        (RedactionProof::AwaitingCaller, Unproven::AskCaller) => {
            (!owner.observed_native_sessions.is_empty()).then_some(AWAITING_SECRETS)
        }
        (RedactionProof::Changed, Unproven::Keep) if recorded => Some(AWAITING_CREDENTIALS),
        (RedactionProof::Changed, Unproven::AskCaller) => match lost {
            Some(lost) if lost.undecided(lease, &owner.execution_id).await => {
                Some(AWAITING_CREDENTIALS)
            }
            _ => None,
        },
        _ => None,
    };
    if wait.is_some() {
        // The set is not proven yet, so only hook state is judged here;
        // the publication judges the records through the proven set.
        match spec.purge_excluded(&lease.run_dir(&owner.execution_id), None) {
            Ok(purged) => record_refused(m, &purged, &[]),
            // The agent wrote this tree. One that cannot be reduced never can
            // be: it is dropped, as at an ordinary end, and holds nobody up.
            Err(error) if spec.identity == HistoryIdentity::Aw => {
                tracing::warn!(execution = %owner.execution_id, %error, "a lost aw run cannot be reduced to its history");
                wait = None;
            }
            Err(error) => return Err(error.into()),
        }
    }
    match (proof, wait) {
        (RedactionProof::Proven(set), _) => return Ok(Some(set)),
        (_, Some(reason)) => {
            let excess = (m.pending.len() + 1).saturating_sub(MAX_PENDING);
            let oldest: Vec<_> = m.pending.iter().take(excess).cloned().collect();
            discard(lease, m, &oldest)?;
            m.pending.push(PendingHistory {
                execution_id: owner.execution_id.clone(),
                native_sessions: owner.observed_native_sessions.clone(),
                base_generation: owner.base_generation,
                since: now(),
                worker: owner.worker,
                git_identity: owner.git_identity.clone(),
                published: false,
            });
            retained(m, reason);
            inactive(m);
            lease.write_manifest(m)?;
        }
        (_, None) => {
            // The refusal is written first: a crash in between must not
            // leave a conversation that merely looks unknown.
            m.refuse(
                owner.observed_native_sessions.clone(),
                &owner.execution_id,
                CREDENTIALS_CHANGED,
            );
            retained(m, CREDENTIALS_CHANGED);
            lease.write_manifest(m)?;
            lease.remove_run_dir(&owner.execution_id)?;
            inactive(m);
            lease.write_manifest(m)?;
        }
    }
    Ok(None)
}

/// Lock a profile to recover its lost run. Another recovery or a settling
/// history only holds the lock for a moment, so that is waited out; a run
/// that goes on holds it for longer.
async fn lock_soon(layout: &ProfileLayout) -> Result<Option<ProfileLease>, CommandError> {
    let until = tokio::time::Instant::now() + settings_profile::LOCK_WAIT;
    loop {
        if let Some(lease) = layout.try_lock(Duration::ZERO)? {
            return Ok(Some(lease));
        }
        if tokio::time::Instant::now() >= until {
            return Ok(None);
        }
        tokio::time::sleep(settings_profile::LOCK_POLL).await;
    }
}

/// Keep the hashes of `set` for `execution`. A run whose set cannot be
/// recorded still runs; its history is then lost with a crash.
pub(super) fn record_redaction(
    lease: &ProfileLease,
    key: &RedactionKeyFile,
    execution: &ExecutionId,
    set: &RedactionSet,
    caller: &RedactionSet,
) -> Result<(), CommandError> {
    match RunDigest::for_new_run(key, execution) {
        Ok(digest) => {
            let path = lease.redaction_record_path(execution);
            RunLedger::start(path, digest, set, caller).map_err(|_| {
                CommandError::Other("the run's redaction record could not be kept".into())
            })
        }
        Err(error) => {
            tracing::warn!(%execution, %error, "this run's history could not be proven after a crash");
            Ok(())
        }
    }
}

fn retained(m: &mut ProfileManifest, reason: &str) {
    m.last_publication = Some(ProfilePublication {
        generation: m.current_generation,
        at: now(),
        status: PublicationStatus::RetainedPrevious,
        reason: Some(reason.into()),
        report: Default::default(),
    });
}

/// End the wait of `runs`: their conversations are refused, and their private
/// copies and hashes go. A crash in between repeats the rest later.
pub(super) fn discard(
    lease: &ProfileLease,
    m: &mut ProfileManifest,
    runs: &[PendingHistory],
) -> Result<(), CommandError> {
    if runs.is_empty() {
        return Ok(());
    }
    for run in runs {
        m.refuse(
            run.native_sessions.clone(),
            &run.execution_id,
            CREDENTIALS_CHANGED,
        );
    }
    let reason = m
        .last_publication
        .as_ref()
        .and_then(|p| p.reason.as_deref());
    if matches!(reason, Some(AWAITING_SECRETS | AWAITING_CREDENTIALS)) {
        retained(m, CREDENTIALS_CHANGED);
    }
    lease.write_manifest(m)?;
    for run in runs {
        lease.remove_run_dir(&run.execution_id)?;
        m.pending
            .retain(|pending| pending.execution_id != run.execution_id);
    }
    lease.write_manifest(m)?;
    Ok(())
}

/// A conversation that an interrupted run left unusable is refused, whatever
/// an earlier generation still holds of it.
pub(super) fn check_resumable(
    m: &ProfileManifest,
    id: &NativeSessionId,
) -> Result<(), CommandError> {
    let refused = |reason| {
        Err(CommandError::CredentialsChanged {
            id: id.to_string(),
            reason,
        })
    };
    if m.pending.iter().any(|run| run.native_sessions.contains(id)) {
        return refused(SEND_SECRETS);
    }
    if m.refused.iter().any(|refusal| &refusal.id == id) {
        return refused(CHANGED);
    }
    Ok(())
}

/// Why a profile is still held. Whoever starts an agent may read this, so it
/// names no path and no runtime endpoint; the record and the log have those.
pub(super) fn held_reason(m: &ProfileManifest) -> &'static str {
    match m.cleanup.as_ref().map(|cleanup| cleanup.reason) {
        Some(CleanupReason::LivenessUnknown) => {
            "its container may still exist, or awman cannot tell whose it is"
        }
        Some(CleanupReason::RuntimeUnavailable) => {
            "the runtime that ran it does not answer, or awman now uses another one"
        }
        Some(CleanupReason::CleanupTimeout) => "the runtime did not answer in time",
        Some(CleanupReason::SnapshotRejected) => "its history could not be sanitized",
        Some(CleanupReason::SnapshotIo) => "its history could not be read or saved",
        _ => "its awman process ended before the cleanup",
    }
}

/// Look for a lost launch's container with [`LaunchClient::end`] around it: a
/// client that is left can create the container after the look, so only a look
/// that follows the last client proves that it is gone. The look comes even
/// when a client cannot be ended: that must never keep a container alive that
/// is there to be stopped, and it may be the container that keeps the client.
///
/// [`LaunchClient::end`]: crate::engine::agent_runtime::launch_client::LaunchClient::end
pub(super) fn confirm_gone(
    deadline: Instant,
    end_clients: impl Fn(Instant) -> Result<(), EngineError>,
    look: impl Fn() -> Result<bool, EngineError>,
) -> Result<bool, EngineError> {
    let now = Instant::now();
    let ended = end_clients(now + deadline.saturating_duration_since(now) / 4);
    let gone = look()?;
    if ended.is_ok() || !gone {
        return Ok(gone);
    }
    end_clients(deadline)?;
    look()
}

/// The endpoint that ran an execution is the only one that can prove its
/// container gone. A record without one keeps the comparison by runtime kind.
pub(super) fn verify_endpoint(
    runtime: &dyn AgentRuntimeEngine,
    owner: &ProfileOwner,
) -> Result<(), EngineError> {
    let Some(expected) = &owner.runtime_endpoint else {
        return Ok(());
    };
    let current = runtime.project_runtime_endpoint()?;
    if &current == expected {
        return Ok(());
    }
    Err(EngineError::Config(format!(
        "this run was started on runtime endpoint {expected}, and awman now uses {current}; \
         start awman against the endpoint that ran it"
    )))
}

/// The endpoint to record for a run that starts. A runtime without endpoint
/// identity records none; one that does not answer cannot run anything.
pub(super) fn current_endpoint(
    runtime: &dyn AgentRuntimeEngine,
) -> Result<Option<String>, EngineError> {
    match runtime.project_runtime_endpoint() {
        Ok(endpoint) => Ok(Some(endpoint)),
        Err(EngineError::NotImplemented(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Stop and remove the container of a lost launch, in whatever state it is:
/// one that was created and never started is in no listing of running or
/// stopped containers. It is looked up by its name and by its label.
/// Without `stop` it is only looked for.
/// `Ok(true)` when none is left; `saw` is told when one was there.
pub(super) fn remove_lost_container(
    runtime: &dyn AgentRuntimeEngine,
    owner: &ProfileOwner,
    deadline: Instant,
    stop: bool,
    saw: impl Fn(),
) -> Result<bool, EngineError> {
    let execution = owner.execution_id.as_str();
    let find = || lost_containers(runtime, owner);
    for (handle, label) in find()? {
        if label.as_deref() != Some(execution) {
            // The name is this execution's own, but the runtime does not say
            // whose container it is. Nothing is removed on a guess.
            return Ok(false);
        }
        saw();
        if !stop {
            return Ok(false);
        }
        // Nobody waits for this agent any more, and its output is lost.
        let kill = StopRequest::kill(deadline.saturating_duration_since(Instant::now()));
        runtime.stop(&handle, &kill)?.into_result()?;
        if let Some(Some(label)) = label_of(runtime, &handle)? {
            if label == execution {
                runtime.remove_agent_checked(&handle, execution)?;
            }
        }
    }
    Ok(find()?.is_empty())
}

/// The execution label of `handle`; the outer `None` when it is gone.
fn label_of(
    runtime: &dyn AgentRuntimeEngine,
    handle: &AgentHandle,
) -> Result<Option<Option<String>>, EngineError> {
    match runtime.resource_label(handle, settings_profile::EXECUTION_LABEL) {
        Ok(label) => Ok(Some(label)),
        Err(EngineError::AgentNotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Containers in every state that are this execution's by label, or that
/// have its name and no readable label.
fn lost_containers(
    runtime: &dyn AgentRuntimeEngine,
    owner: &ProfileOwner,
) -> Result<Vec<(AgentHandle, Option<String>)>, EngineError> {
    let execution = owner.execution_id.as_str();
    let mut handles = runtime.list_all_with_name_prefix(&owner.resource_name)?;
    handles.retain(|handle| handle.name == owner.resource_name);
    match runtime.list_all_with_label(settings_profile::EXECUTION_LABEL, execution) {
        Ok(labelled) => handles.extend(labelled),
        Err(EngineError::UnsupportedOnRuntime { .. } | EngineError::NotImplemented(_)) => {}
        Err(error) => return Err(error),
    }
    // Also by its configured name, for a listing that lags behind.
    handles.push(AgentHandle {
        id: owner.resource_name.clone(),
        name: owner.resource_name.clone(),
        image_tag: String::new(),
        started_at: Utc::now(),
    });
    let mut found: Vec<(AgentHandle, Option<String>)> = Vec::new();
    for handle in handles {
        if found.iter().any(|(known, _)| known.name == handle.name) {
            continue;
        }
        if let Some(label) = label_of(runtime, &handle)? {
            if label.as_deref().is_none_or(|label| label == execution) {
                found.push((handle, label));
            }
        }
    }
    Ok(found)
}

/// What recovery did with the profile of a lost run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileRecoveryOutcome {
    /// No profile of this repository is held by the execution any more, and
    /// none waits for its secrets.
    NothingToDo,
    /// The redacted history is saved; its conversation can be resumed.
    Published { generation: u64 },
    /// The profile is free. The history waits for the command's secrets, or
    /// for a process that knows the run's credentials.
    AwaitingSecrets { until: DateTime<Utc> },
    /// The profile is free, and nothing of the run was published. The reason
    /// is `credentials_changed` or says why there was nothing to publish.
    Discarded { reason: String },
    /// The profile stays held, for example because a container may still
    /// run. Asking again later is safe and repeats what is missing.
    Held { reason: String },
}

/// Recovers the profiles of lost runs. See the [module](self).
#[derive(Clone)]
pub struct ProfileRecovery {
    runtime: Arc<dyn AgentRuntimeEngine>,
    credentials: Arc<dyn RunCredentials>,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

impl ProfileRecovery {
    pub fn new(engines: &Engines) -> Self {
        Self::with(
            engines.runtime.clone(),
            Arc::new(EngineCredentials(engines.clone())),
        )
    }

    pub fn with(
        runtime: Arc<dyn AgentRuntimeEngine>,
        credentials: Arc<dyn RunCredentials>,
    ) -> Self {
        Self {
            runtime,
            credentials,
            clock: Arc::new(Utc::now),
        }
    }

    /// A recovery that can resolve no credential: it only ever publishes the
    /// history of a run that was given none.
    pub(super) fn without_credentials(runtime: Arc<dyn AgentRuntimeEngine>) -> Self {
        Self::with(runtime, Arc::new(NoCredentials))
    }

    pub fn with_clock(mut self, clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Settle the profile of the lost run `execution_id`, once its container
    /// is confirmed gone. This confirms it again: it ends a runtime client
    /// that lives on, and stops and removes a container that it finds. The
    /// history is then published, set aside or refused, and the profile is
    /// free without `agents profile close`. Safe to call again at any time.
    ///
    /// For the daemon that ran the execution: only for its own runs is a
    /// credential that it cannot find again a changed one.
    pub async fn recover_lost_run(
        &self,
        session: &Session,
        execution_id: &ExecutionId,
    ) -> Result<ProfileRecoveryOutcome, CommandError> {
        for row in rows(session, None)? {
            if row.execution_id.as_ref() == Some(execution_id) {
                return self
                    .recover(session, &row, ReconcileMode::RecoverLost, true)
                    .await;
            }
            let waits = |run: &PendingHistory| &run.execution_id == execution_id;
            if let Some(run) = row.pending.iter().find(|run| waits(run)) {
                return self.settle_again(session, &row, run).await;
            }
        }
        Ok(ProfileRecoveryOutcome::NothingToDo)
    }

    /// Look at every profile of the session's repository that a lost run
    /// still holds, and end the waits that lasted too long. Commands wait for
    /// this, so nothing is stopped here: a container that is left keeps only
    /// its own profile held, until a launch wants that profile, the command's
    /// cleanup or [`ProfileUpkeep`](super::profile_upkeep::ProfileUpkeep).
    pub async fn reconcile_repository(&self, session: &Session) -> Result<(), CommandError> {
        for row in rows(session, None)? {
            let outcome = if row.state.admits_writer() {
                self.end_waits(&layout_of(session, &row)?.1, &row.pending)
            } else {
                let look = ReconcileMode::VerifyLost;
                self.recover(session, &row, look, false).await.map(drop)
            };
            unless_ok(&row, outcome);
        }
        Ok(())
    }

    /// Release the profiles called `names` for a launch that wants them:
    /// stop what a lost run left, and publish the histories that this process
    /// can prove. Other profiles are not looked at.
    pub async fn recover_requested(
        &self,
        session: &Session,
        agent: Option<&AgentName>,
        names: &[SettingsProfileName],
    ) -> Result<(), CommandError> {
        for row in rows(session, agent)? {
            if !names.iter().any(|name| name.as_str() == row.name) {
                continue;
            }
            let outcome = if row.state.admits_writer() {
                self.publish_proven(session, &row).await
            } else {
                let stop = ReconcileMode::RecoverLost;
                self.recover(session, &row, stop, false).await.map(drop)
            };
            unless_ok(&row, outcome);
        }
        Ok(())
    }

    /// [`settings_profile::enter`] for a launch: recover first, then settle a
    /// conversation that waits for the secrets which this command brings.
    pub async fn enter(
        &self,
        session: &Session,
        agent: &AgentName,
        request: &ProfileRequest,
        run: &AgentRunOptions,
        def: &AgentDefinition,
    ) -> Result<Option<ProfileSession>, CommandError> {
        if let Some(name) = &request.name {
            self.recover_requested(session, Some(agent), std::slice::from_ref(name))
                .await?;
            if let (Some(id), Some(spec)) = (&request.agent_session, &def.profile_state) {
                self.settle_resumed(session, agent, name, id, spec).await?;
            }
        }
        let session = session.clone();
        let agent = agent.clone();
        let mut request = request.clone();
        request.worker |= self.credentials.for_worker_command();
        let run = run.clone();
        let def = def.clone();
        let runtime = self.runtime.clone();
        tokio::task::spawn_blocking(move || {
            settings_profile::enter_sync(&session, &agent, &request, &run, &def, runtime)
        })
        .await
        .map_err(|e| CommandError::Other(format!("profile admission worker failed: {e}")))?
    }

    /// `agents profile close`: stop what the run left, publish what can be
    /// proven, and end every wait.
    pub async fn close(
        &self,
        session: &Session,
        agent: &AgentName,
        lease: &ProfileLease,
        mut m: ProfileManifest,
        spec: Option<ProfileStateSpec>,
    ) -> Result<ProfileManifest, CommandError> {
        if !m.state.admits_writer() {
            let runtime = settings_profile::recorded_runtime(session, &m, self.runtime.clone());
            m = settings_profile::reconcile_inner(
                lease,
                m,
                ReconcileMode::StopOwned,
                runtime,
                spec,
                TurnStateAtExit::Interrupted,
                RunHistory::Recovered(Some(Box::new(self.lost(session, agent)?)), Unproven::Refuse),
            )
            .await?;
        }
        let waiting = m.pending.clone();
        discard(lease, &mut m, &waiting)?;
        Ok(m)
    }

    pub(super) fn lost(
        &self,
        session: &Session,
        agent: &AgentName,
    ) -> Result<LostHistory, CommandError> {
        Ok(LostHistory {
            key: redaction_key(session)?,
            session: session.clone(),
            agent: agent.clone(),
            credentials: self.credentials.clone(),
            resolved: Default::default(),
        })
    }

    /// `daemon` when the daemon that ran the execution asks.
    async fn recover(
        &self,
        session: &Session,
        row: &ProfileListing,
        mode: ReconcileMode,
        daemon: bool,
    ) -> Result<ProfileRecoveryOutcome, CommandError> {
        let (agent, layout) = layout_of(session, row)?;
        let Some(lease) = lock_soon(&layout).await? else {
            return Ok(held("another awman process uses the profile"));
        };
        let Some(m) = lease.read_manifest()? else {
            return Ok(ProfileRecoveryOutcome::NothingToDo);
        };
        let definition = crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)?;
        let Some(spec) = definition.profile_state.clone() else {
            return Ok(held("the agent declares no profile state layout any more"));
        };
        let runtime = settings_profile::recorded_runtime(session, &m, self.runtime.clone());
        let ours = daemon && m.owner.as_ref().is_some_and(|owner| owner.worker);
        let unproven = if ours {
            Unproven::AskCaller
        } else {
            Unproven::Keep
        };
        let history = RunHistory::Recovered(Some(Box::new(self.lost(session, &agent)?)), unproven);
        self.settle_lost(&lease, m, mode, runtime, spec, history)
            .await
    }

    /// Recover a lost run without its session, so without any credential: its
    /// container goes, the profile is released, and its history waits.
    pub(super) async fn recover_unattended(
        &self,
        layout: &ProfileLayout,
        spec: ProfileStateSpec,
    ) -> Result<ProfileRecoveryOutcome, CommandError> {
        let Some(lease) = lock_soon(layout).await? else {
            return Ok(held("another awman process uses the profile"));
        };
        let Some(m) = lease.read_manifest()? else {
            return Ok(ProfileRecoveryOutcome::NothingToDo);
        };
        if m.state_layout != spec.layout_key() {
            return Ok(held("the profile has another provider state layout"));
        }
        let (mode, runtime) = (ReconcileMode::RecoverLost, self.runtime.clone());
        let history = RunHistory::Recovered(None, Unproven::Keep);
        self.settle_lost(&lease, m, mode, runtime, spec, history)
            .await
    }

    async fn settle_lost(
        &self,
        lease: &ProfileLease,
        mut m: ProfileManifest,
        mode: ReconcileMode,
        runtime: Arc<dyn AgentRuntimeEngine>,
        spec: ProfileStateSpec,
        history: RunHistory,
    ) -> Result<ProfileRecoveryOutcome, CommandError> {
        self.discard_expired(lease, &mut m)?;
        let Some(owner) = m.owner.clone() else {
            return Ok(ProfileRecoveryOutcome::NothingToDo);
        };
        let before = m.current_generation;
        let turn = TurnStateAtExit::Interrupted;
        let m =
            settings_profile::reconcile_inner(lease, m, mode, runtime, Some(spec), turn, history)
                .await?;
        if !m.state.admits_writer() {
            let detail = m.cleanup.as_ref().and_then(|c| c.last_error.as_deref());
            tracing::warn!(profile = %m.name, execution = %owner.execution_id, detail, "the profile of a lost run stays held");
            return Ok(held(held_reason(&m)));
        }
        let waits = |run: &&PendingHistory| run.execution_id == owner.execution_id;
        if let Some(run) = m.pending.iter().find(waits) {
            return Ok(awaiting(run));
        }
        if m.current_generation > before || m.current_generation > owner.base_generation {
            return Ok(ProfileRecoveryOutcome::Published {
                generation: m.current_generation,
            });
        }
        Ok(ProfileRecoveryOutcome::Discarded {
            reason: m
                .last_publication
                .and_then(|publication| publication.reason)
                .unwrap_or_else(|| "the run left no history".into()),
        })
    }

    fn expired(&self, run: &PendingHistory) -> bool {
        if run.published {
            return true;
        }
        let Ok(since) = DateTime::parse_from_rfc3339(&run.since) else {
            return true;
        };
        let waited = (self.clock)().signed_duration_since(since);
        // A start in the future means that the clock was set back. The wait
        // must not become longer than it may be.
        waited >= awman_time::Duration::from_std(SECRETS_WAIT).expect("a bounded wait")
            || waited < awman_time::Duration::minutes(-5)
    }

    fn discard_expired(
        &self,
        lease: &ProfileLease,
        m: &mut ProfileManifest,
    ) -> Result<(), CommandError> {
        let expired: Vec<_> = m
            .pending
            .iter()
            .filter(|run| self.expired(run))
            .cloned()
            .collect();
        discard(lease, m, &expired)
    }

    /// End the waits of one profile that lasted too long. `pending` is what
    /// its record said without the lock. Needs no credential.
    pub(super) fn end_waits(
        &self,
        layout: &ProfileLayout,
        pending: &[PendingHistory],
    ) -> Result<(), CommandError> {
        // The profile is only locked when there is something to do: a lock
        // held for a moment makes another command's launch fail.
        if !pending.iter().any(|run| self.expired(run)) || !layout.exists() {
            return Ok(());
        }
        let Some(lease) = layout.try_lock(Duration::ZERO)? else {
            return Ok(());
        };
        match lease.read_manifest()? {
            Some(mut m) => self.discard_expired(&lease, &mut m),
            None => Ok(()),
        }
    }

    /// Publish the waiting histories of a free profile that this process can
    /// prove. The others keep waiting.
    async fn publish_proven(
        &self,
        session: &Session,
        row: &ProfileListing,
    ) -> Result<(), CommandError> {
        if row.pending.is_empty() {
            return Ok(());
        }
        let (agent, layout) = layout_of(session, row)?;
        let Some(lease) = layout.try_lock(Duration::ZERO)? else {
            return Ok(());
        };
        let Some(mut m) = lease.read_manifest()? else {
            return Ok(());
        };
        self.discard_expired(&lease, &mut m)?;
        let definition = crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)?;
        let Some(spec) = definition.profile_state.as_ref() else {
            return Ok(());
        };
        let lost = self.lost(session, &agent)?;
        for run in m.pending.clone() {
            if let RedactionProof::Proven(set) = lost
                .check(&lease, &run.execution_id, &run.git_identity)
                .await?
            {
                publish_waiting(&lease, &mut m, run, spec, set).await?;
            }
        }
        Ok(())
    }

    /// The daemon asks again about a run whose history already waits, perhaps
    /// because another process released the profile first.
    async fn settle_again(
        &self,
        session: &Session,
        row: &ProfileListing,
        run: &PendingHistory,
    ) -> Result<ProfileRecoveryOutcome, CommandError> {
        let (agent, layout) = layout_of(session, row)?;
        let Some(lease) = layout.try_lock(Duration::ZERO)? else {
            // The container is gone, and the history can wait.
            return Ok(awaiting(run));
        };
        let Some(mut m) = lease.read_manifest()? else {
            return Ok(ProfileRecoveryOutcome::NothingToDo);
        };
        self.discard_expired(&lease, &mut m)?;
        let current = |m: &ProfileManifest| {
            let mut pending = m.pending.iter();
            pending
                .find(|p| p.execution_id == run.execution_id)
                .cloned()
        };
        let Some(run) = current(&m).filter(|_| m.state.admits_writer()) else {
            return Ok(ProfileRecoveryOutcome::NothingToDo);
        };
        let definition = crate::engine::agent::AgentRegistry::resolve_for_session(session, &agent)?;
        let Some(spec) = definition.profile_state.as_ref() else {
            return Ok(awaiting(&run));
        };
        let lost = self.lost(session, &agent)?;
        let discarded = || {
            Ok(ProfileRecoveryOutcome::Discarded {
                reason: CREDENTIALS_CHANGED.into(),
            })
        };
        match lost
            .check(&lease, &run.execution_id, &run.git_identity)
            .await?
        {
            RedactionProof::Proven(set) => {
                match publish_waiting(&lease, &mut m, run, spec, set).await {
                    Ok(()) => Ok(ProfileRecoveryOutcome::Published {
                        generation: m.current_generation,
                    }),
                    Err(CommandError::NativeSessionNotFound) => discarded(),
                    Err(error) => Err(error),
                }
            }
            RedactionProof::AwaitingCaller if !run.native_sessions.is_empty() => Ok(awaiting(&run)),
            _ if !run.worker => Ok(awaiting(&run)),
            _ if lost.undecided(&lease, &run.execution_id).await => Ok(awaiting(&run)),
            _ => {
                discard(&lease, &mut m, &[run])?;
                discarded()
            }
        }
    }

    /// `id` is resumed while its history may wait for secrets: check it with
    /// the ones that came with this command.
    async fn settle_resumed(
        &self,
        session: &Session,
        agent: &AgentName,
        name: &SettingsProfileName,
        id: &NativeSessionId,
        spec: &ProfileStateSpec,
    ) -> Result<(), CommandError> {
        let repo = ProfileRepoBinding::from_session(session)?;
        let paths = DataPaths::from_env(session.env())?;
        let layout = ProfileLayout::new(&paths, &repo, agent, name);
        if !layout.exists() {
            return Ok(());
        }
        let Some(lease) = layout.try_lock(Duration::ZERO)? else {
            return Ok(()); // The admission that follows reports it.
        };
        let Some(mut m) = lease.read_manifest()? else {
            return Ok(());
        };
        let waiting = m
            .pending
            .iter()
            .find(|run| run.native_sessions.contains(id))
            .cloned();
        let Some(run) = waiting.filter(|_| m.state.admits_writer()) else {
            return Ok(());
        };
        let lost = self.lost(session, agent)?;
        match lost
            .check(&lease, &run.execution_id, &run.git_identity)
            .await?
        {
            RedactionProof::Proven(set) => publish_waiting(&lease, &mut m, run, spec, set).await,
            // Nothing was sent, so nothing was wrong: the copy keeps waiting.
            RedactionProof::AwaitingCaller if !self.credentials.command_brought_secrets() => {
                check_resumable(&m, id)
            }
            _ if lost.undecided(&lease, &run.execution_id).await => {
                Err(CommandError::CredentialsChanged {
                    id: id.to_string(),
                    reason: UNREADABLE,
                })
            }
            _ => {
                discard(&lease, &mut m, &[run])?;
                check_resumable(&m, id)
            }
        }
    }
}

/// The profiles of the session's repository, as their records read now.
fn rows(session: &Session, agent: Option<&AgentName>) -> Result<Vec<ProfileListing>, CommandError> {
    let repo = ProfileRepoBinding::from_session(session)?;
    let paths = DataPaths::from_env(session.env())?;
    Ok(list_profiles(&paths, &repo, agent)?)
}

fn layout_of(
    session: &Session,
    row: &ProfileListing,
) -> Result<(AgentName, ProfileLayout), CommandError> {
    let repo = ProfileRepoBinding::from_session(session)?;
    let paths = DataPaths::from_env(session.env())?;
    let agent = AgentName::new(&row.agent)?;
    let name =
        SettingsProfileName::parse(&row.name).map_err(|e| CommandError::Other(e.to_string()))?;
    let layout = ProfileLayout::new(&paths, &repo, &agent, &name);
    Ok((agent, layout))
}

/// One profile's failure never keeps the others from being looked at.
fn unless_ok(row: &ProfileListing, outcome: Result<(), CommandError>) {
    if let Err(error) = outcome {
        tracing::warn!(profile=%row.name, %error, "profile reconciliation failed; continuing with other profiles");
    }
}

fn held(reason: &str) -> ProfileRecoveryOutcome {
    ProfileRecoveryOutcome::Held {
        reason: reason.into(),
    }
}

fn awaiting(run: &PendingHistory) -> ProfileRecoveryOutcome {
    let since = DateTime::parse_from_rfc3339(&run.since)
        .map_or_else(|_| Utc::now(), |since| since.with_timezone(&Utc));
    ProfileRecoveryOutcome::AwaitingSecrets {
        until: since + SECRETS_WAIT,
    }
}

pub(super) fn redaction_key(session: &Session) -> Result<RedactionKeyFile, CommandError> {
    Ok(RedactionKeyFile::new(
        DataPaths::from_env(session.env())?.daemon(),
    ))
}

/// Remember why aw's sessions were left out.
pub(super) fn record_refused(
    m: &mut ProfileManifest,
    report: &SessionReport,
    kept: &[NativeSessionId],
) {
    if !report.refused.is_empty() {
        tracing::warn!(
            sessions = report.refused.len(),
            "aw profile excluded sessions that cannot be resumed safely"
        );
    }
    if !report.hooks.is_empty() {
        tracing::info!(hooks = ?report.hooks, "aw profile dropped hook state");
    }
    m.refused_sessions.extend(report.refused.clone());
    for id in kept {
        m.refused_sessions.remove(id.as_str());
    }
    while m.refused_sessions.len() > 128 {
        m.refused_sessions.pop_first();
    }
}

/// Publish a waiting run's history into the newest generation.
async fn publish_waiting(
    lease: &ProfileLease,
    m: &mut ProfileManifest,
    run: PendingHistory,
    spec: &ProfileStateSpec,
    set: RedactionSet,
) -> Result<(), CommandError> {
    let stage = lease.begin_staging()?;
    let (export, copy, staging) = (
        spec.clone(),
        lease.run_dir(&run.execution_id),
        stage.clone(),
    );
    let base = lease.generation_tree(run.base_generation);
    let current = lease.generation_tree(m.current_generation);
    let snapshot = tokio::task::spawn_blocking(move || {
        export.export_merged(&copy, &staging, &set, &base, &current)
    })
    .await
    .map_err(|e| CommandError::Other(format!("profile export worker failed: {e}")))??;
    let kept = |id: &NativeSessionId| snapshot.sessions.contains(id);
    if !run.native_sessions.iter().all(kept) {
        // The newer history and this one share a file, and the newer one
        // wins. What is left cannot be resumed.
        discard(lease, m, &[run])?;
        return Err(CommandError::NativeSessionNotFound);
    }
    let generation = m.current_generation + 1;
    // A run that was lost before it named its conversation may still have
    // saved one, as an ordinary publication would find it.
    let mut found = run.native_sessions.clone();
    found.extend(
        snapshot
            .sessions
            .iter()
            .filter(|id| {
                let named = |record: &NativeSessionRecord| &record.id == *id;
                !run.native_sessions.contains(id)
                    && !m.native_sessions.iter().any(named)
                    && (spec.allow_leading_dash || !id.as_str().starts_with('-'))
            })
            .cloned(),
    );
    if found.len() + m.native_sessions.len() > MAX_NATIVE_SESSIONS {
        return Err(CommandError::Other(
            "native session record budget exceeded".into(),
        ));
    }
    m.native_sessions
        .retain(|record| kept(&record.id) && !run.native_sessions.contains(&record.id));
    for record in &mut m.native_sessions {
        record.last_generation = generation;
    }
    for id in &found {
        m.native_sessions.push(NativeSessionRecord {
            id: id.clone(),
            first_generation: generation,
            last_generation: generation,
            created_at: run.since.clone(),
            last_used_at: now(),
            execution_id: run.execution_id.clone(),
            turn_state: TurnStateAtExit::Interrupted,
        });
    }
    record_refused(m, &snapshot.report, &found);
    m.current_generation = generation;
    m.history_unavailable = snapshot.history_unavailable;
    m.last_publication = Some(ProfilePublication {
        generation,
        at: now(),
        status: PublicationStatus::Published,
        reason: None,
        report: snapshot.report,
    });
    // From here on the entry only says that its copy must go.
    for pending in &mut m.pending {
        if pending.execution_id == run.execution_id {
            pending.published = true;
            pending.native_sessions.clear();
        }
    }
    lease.publish(stage, m)?;
    let published: Vec<_> = m
        .pending
        .iter()
        .filter(|pending| pending.published)
        .cloned()
        .collect();
    discard(lease, m, &published)?;
    lease.prune_generations(&[generation, generation.saturating_sub(1)])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// `lives`: how many looks the client outlives.
    fn confirm(lives: usize, found: bool) -> (Option<bool>, String) {
        let (looks, steps) = (Cell::new(0), RefCell::new(String::new()));
        let result = confirm_gone(
            Instant::now() + Duration::from_secs(20),
            |by| {
                assert!(by <= Instant::now() + Duration::from_secs(20));
                steps.borrow_mut().push('c');
                if looks.get() >= lives {
                    Ok(())
                } else {
                    Err(EngineError::Container("still there".into()))
                }
            },
            || {
                steps.borrow_mut().push('l');
                looks.set(looks.get() + 1);
                Ok(!found)
            },
        );
        (result.ok(), steps.into_inner())
    }

    /// The container of a client that cannot be ended is stopped all the
    /// same, and only a look after the last client proves anything.
    #[test]
    fn a_client_that_stays_never_keeps_its_container_from_being_looked_for() {
        assert_eq!(confirm(0, false), (Some(true), "cl".into()));
        assert_eq!(confirm(1, false), (Some(true), "clcl".into()));
        assert_eq!(confirm(9, false), (None, "clc".into()));
        assert_eq!(confirm(9, true), (Some(false), "cl".into()));
    }
}
