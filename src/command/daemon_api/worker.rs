//! Typed worker operations and their shared handles. No HTTP router lives here.
use crate::command::commands::api_server::admission::ApiAdmission;
use crate::command::commands::api_server::event_bus::EventBus;
use crate::command::commands::api_server::session_setup::SessionSetupBus;
use crate::command::commands::api_server::{
    ApiSessionLifecycle, CancelOutcome, CommandCanceller, TokenRegistry,
};
use crate::command::session_leases::{epoch_field, LeaseAnswer, SessionLeases};
use crate::data::api_lifecycle_store::CommandLifecycleStore;
use crate::data::fs::api_db::SqliteSessionStore;
use crate::data::fs::api_paths::ApiPaths;
use crate::data::session_manager::SessionManager;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
// ─── Shared state ────────────────────────────────────────────────────────────
pub struct WorkerApi {
    pub live_config: std::sync::RwLock<Option<crate::data::config::EffectiveConfig>>,
    pub settings_tx: Option<tokio::sync::watch::Sender<crate::data::config::DaemonSettings>>,
    pub store: Arc<SqliteSessionStore>,
    pub lifecycle_store: CommandLifecycleStore,
    pub canceller: CommandCanceller,
    pub setup_cancels: Arc<TokenRegistry>,
    pub paths: ApiPaths,
    pub workdirs: Vec<PathBuf>,
    pub workdir_roots: Vec<PathBuf>,
    pub started_at: Instant,
    pub setup_stopping: std::sync::atomic::AtomicBool,
    pub snapshots: Arc<super::session_snapshots::SessionSnapshotWork>,
    pub leases: Arc<SessionLeases>,
    pub task_handles: tokio::sync::Mutex<Vec<crate::command::session_lifecycle::SessionSetupTask>>,
    pub engines: crate::command::dispatch::Engines,
    pub sessions: Arc<SessionManager>,
    pub event_buses: Arc<tokio::sync::Mutex<HashMap<String, Arc<EventBus>>>>,
    pub setup_buses: tokio::sync::Mutex<HashMap<String, Arc<SessionSetupBus>>>,
}

impl WorkerApi {
    pub fn verbose_setup(&self) -> bool {
        self.live_config
            .read()
            .expect("worker config lock")
            .as_ref()
            .map(|config| config.daemon().verbose_setup)
            .unwrap_or_else(|| {
                crate::data::config::daemon::DaemonSettings::from_merged(
                    &self
                        .engines
                        .global_config
                        .daemon
                        .clone()
                        .unwrap_or_default(),
                )
                .verbose_setup
            })
    }

    pub fn push_enabled(&self) -> bool {
        self.live_config
            .read()
            .expect("worker config lock")
            .as_ref()
            .map(|config| config.daemon().worker.push_enabled)
            .unwrap_or_else(|| {
                crate::data::config::daemon::DaemonSettings::from_merged(
                    &self
                        .engines
                        .global_config
                        .daemon
                        .clone()
                        .unwrap_or_default(),
                )
                .worker
                .push_enabled
            })
    }
    /// The setting for new workspace snapshots.
    pub fn snapshot_method(&self) -> crate::data::workspace_snapshot::SnapshotMethodName {
        let live = self.live_config.read().expect("worker config lock");
        live.as_ref()
            .map(|config| config.daemon().worker.snapshot_method)
            .unwrap_or_default()
    }

    pub fn admission(&self) -> ApiAdmission {
        let live = self.live_config.read().expect("worker config lock").clone();
        let mut engines = self.engines.clone();
        let (workdirs, roots) = if let Some(config) = live {
            let mut snapshot = config.config().clone();
            // The effective file view may omit the builtin directory when it
            // was defaulted at startup. Keep the resolved process baseline;
            // admission must compare repository values with that exact binding.
            if let Some(dir) = self.engines.process_binding().builtin_state_dir {
                snapshot
                    .runtime
                    .get_or_insert_with(Default::default)
                    .builtin
                    .get_or_insert_with(Default::default)
                    .state_dir = Some(dir);
            }
            engines.global_config = Arc::new(snapshot);
            (
                config
                    .worker_push_work_dirs()
                    .into_iter()
                    .map(PathBuf::from)
                    .collect(),
                config
                    .worker_push_work_dir_roots()
                    .into_iter()
                    .map(PathBuf::from)
                    .collect(),
            )
        } else {
            (self.workdirs.clone(), self.workdir_roots.clone())
        };
        ApiAdmission::new(
            Arc::clone(&self.store),
            self.lifecycle_store.clone(),
            self.paths.clone(),
            engines,
            Arc::clone(&self.sessions),
            workdirs,
            roots,
        )
        .with_leases(Arc::clone(&self.leases))
    }

    pub fn lifecycle(&self) -> ApiSessionLifecycle {
        ApiSessionLifecycle::new(
            Arc::clone(&self.store),
            self.engines.clone(),
            Arc::clone(&self.sessions),
            self.paths.clone(),
        )
        .with_snapshots(Arc::clone(&self.snapshots))
    }
}

use crate::data::error::DataError;
use crate::data::fs::api_db::{CommandListFilter, CommandRecord, SessionRecord};
use crate::data::fs::api_labels::LabelSelector;
use crate::data::ids::{CommandId, WorkerSessionId};
use crate::data::session_setup_event::SessionSetupStatus;
use crate::data::session_status::SessionStatus;

/// The route operations expose typed inputs independently of HTTP extractors.
pub fn sessions_list(
    api: &WorkerApi,
    status: Option<SessionStatus>,
    setup: Option<SessionSetupStatus>,
    labels: &[LabelSelector],
) -> Result<Vec<SessionRecord>, DataError> {
    api.store.list_sessions_filtered(status, setup, labels)
}
pub fn sessions_get(
    api: &WorkerApi,
    id: &WorkerSessionId,
) -> Result<Option<SessionRecord>, DataError> {
    api.store.get_session(id.as_str())
}
pub fn sessions_lease_release(
    api: &WorkerApi,
    session: &str,
    epoch: Option<&serde_json::Number>,
) -> Result<LeaseAnswer, crate::command::commands::api_server::admission::AdmissionError> {
    use crate::command::commands::api_server::admission::AdmissionError;
    let epoch = epoch
        .ok_or(crate::command::error::CommandError::LeaseRequired)
        .and_then(|epoch| epoch_field("epoch", epoch))
        .map_err(AdmissionError::CommandAdmission)?;
    api.leases.release(session, epoch)
}

/// `epoch`: the owner lease's that the caller holds. Only a user's close needs
/// one; awman's own closes follow from work that has ended already.
pub async fn sessions_delete(
    api: &WorkerApi,
    context: &crate::data::daemon_state::CommandRequestContext,
    id: &WorkerSessionId,
    epoch: Option<&serde_json::Number>,
) -> Result<crate::command::commands::api_server::CloseOutcome, crate::command::error::CommandError>
{
    let epoch = epoch.map(|epoch| epoch_field("epoch", epoch)).transpose()?;
    if epoch.is_some() && !context.may_use_leases() {
        return Err(crate::command::error::CommandError::LeaseOwnerOnly);
    }
    // Repeating the close of a closed session is no error.
    let open = sessions_get(api, id)?.is_some_and(|s| s.status != SessionStatus::Closed);
    if open {
        api.leases.permit(id.as_str(), epoch)?;
    }
    let outcome = api.lifecycle().close_for(id.as_str(), epoch).await?;
    if let Ok(commands) = api.store.list_commands_for_session(id.as_str(), i64::MAX) {
        for command in commands.into_iter().filter(|c| c.status.is_terminal()) {
            api.engines
                .ephemeral_secrets
                .remove(&CommandId::parse(&command.id).expect("persisted command id"));
        }
    }
    Ok(outcome)
}
pub fn sessions_queue(
    api: &WorkerApi,
    id: &WorkerSessionId,
) -> Result<
    Option<crate::command::commands::api_server::runtime::SessionQueueView>,
    crate::command::commands::api_server::runtime::QueueViewError,
> {
    api.lifecycle().queue_view(id.as_str())
}
pub async fn sessions_create(
    api: &Arc<WorkerApi>,
    context: crate::data::daemon_state::CommandRequestContext,
    request: crate::command::commands::api_server::admission::SessionSubmission,
    command: Option<crate::command::commands::api_server::admission::CommandSubmission>,
    close_on_finish: bool,
    journal: Option<&crate::command::commands::api_server::admission::IdempotentAdmission>,
) -> Result<
    crate::command::commands::api_server::admission::AdmittedSession,
    crate::command::commands::api_server::admission::AdmissionError,
> {
    let verbose_setup = api.verbose_setup();
    sessions_create_presented(
        api,
        context,
        request,
        command,
        close_on_finish,
        journal,
        move |id, bus| {
            Box::new(
                crate::command::commands::api_server::session_setup::BusSessionSetupPresenter::new(
                    id,
                    bus,
                    verbose_setup,
                ),
            )
        },
    )
    .await
}

/// Supply presentation without taking ownership of scheduling or finalization.
pub async fn sessions_create_presented(
    api: &Arc<WorkerApi>,
    context: crate::data::daemon_state::CommandRequestContext,
    request: crate::command::commands::api_server::admission::SessionSubmission,
    command: Option<crate::command::commands::api_server::admission::CommandSubmission>,
    close_on_finish: bool,
    journal: Option<&crate::command::commands::api_server::admission::IdempotentAdmission>,
    present: impl FnOnce(
            &str,
            Arc<SessionSetupBus>,
        ) -> Box<dyn crate::command::session_setup::SessionSetupPresenter>
        + Send
        + 'static,
) -> Result<
    crate::command::commands::api_server::admission::AdmittedSession,
    crate::command::commands::api_server::admission::AdmissionError,
> {
    crate::command::session_lifecycle::SessionLifecycle::create(
        api,
        context,
        request,
        command,
        close_on_finish,
        journal,
        present,
    )
    .await
}
pub async fn runs_create(
    api: &Arc<WorkerApi>,
    context: crate::data::daemon_state::CommandRequestContext,
    session: crate::command::commands::api_server::admission::SessionSubmission,
    command: crate::command::commands::api_server::admission::CommandSubmission,
    close_on_finish: bool,
    journal: Option<&crate::command::commands::api_server::admission::IdempotentAdmission>,
) -> Result<
    crate::command::commands::api_server::admission::AdmittedSession,
    crate::command::commands::api_server::admission::AdmissionError,
> {
    sessions_create(
        api,
        context,
        session,
        Some(command),
        close_on_finish,
        journal,
    )
    .await
}
pub fn commands_list(
    api: &WorkerApi,
    query: &CommandListFilter<'_>,
) -> Result<Vec<CommandRecord>, DataError> {
    api.store.list_commands_filtered(query)
}
pub fn commands_get(api: &WorkerApi, id: &CommandId) -> Result<Option<CommandRecord>, DataError> {
    api.store.get_command(id.as_str())
}
pub async fn commands_create(
    api: &WorkerApi,
    context: crate::data::daemon_state::CommandRequestContext,
    id: &WorkerSessionId,
    request: crate::command::commands::api_server::admission::CommandSubmission,
    journal: Option<&crate::command::commands::api_server::admission::IdempotentAdmission>,
) -> Result<
    crate::command::commands::api_server::admission::AdmittedCommand,
    crate::command::commands::api_server::admission::AdmissionError,
> {
    if !api.push_enabled() {
        return Err(
            crate::command::commands::api_server::admission::AdmissionError::FeatureDisabled,
        );
    }
    api.admission()
        .with_request_context(context)
        .admit_command(id.as_str(), request, journal)
        .await
}
pub async fn commands_cancel(
    api: &WorkerApi,
    context: &crate::data::daemon_state::CommandRequestContext,
    id: &CommandId,
) -> Result<
    crate::command::commands::api_server::CancelOutcome,
    crate::command::commands::api_server::runtime::CancelSessionError,
> {
    use crate::command::commands::api_server::runtime::CancelSessionError;
    if !context.may_use_leases() {
        // Over the network, the work of a session's owner can only be read.
        let session = commands_get(api, id).map(|command| command.map(|c| c.session_id));
        let owned = session.and_then(|id| id.map_or(Ok(false), |id| api.leases.is_owned(&id)));
        if owned.map_err(|error| CancelSessionError::Cancel(error.into()))? {
            return Err(CancelSessionError::Cancel(
                crate::command::error::CommandError::LeaseOwnerOnly,
            ));
        }
    }
    let outcome = api
        .lifecycle()
        .cancel_command(
            id.as_str(),
            &api.canceller,
            &api.setup_cancels,
            &api.lifecycle_store,
        )
        .await?;
    if matches!(
        &outcome,
        CancelOutcome::Cancelled(_) | CancelOutcome::AlreadyTerminal(_)
    ) {
        api.engines.ephemeral_secrets.remove(id);
    }
    Ok(outcome)
}
pub fn commands_workflow(
    api: &WorkerApi,
    id: &CommandId,
) -> Result<Option<serde_json::Value>, DataError> {
    let Some(command) = commands_get(api, id)? else {
        return Ok(None);
    };
    api.paths
        .read_command_workflow_state_raw(&command.session_id, id.as_str())?
        .map(|raw| serde_json::from_str(&raw).map_err(|e| DataError::Other(e.to_string())))
        .transpose()
}
pub async fn commands_events(
    api: &WorkerApi,
    command: CommandRecord,
    after: Option<crate::data::execution_event::EventCursor>,
    step: Option<String>,
    poll: std::time::Duration,
) -> crate::command::commands::api_server::command_log_stream::CommandLogStream {
    crate::command::commands::api_server::command_log_stream::CommandLogStream::open(
        api.store.clone(),
        api.paths.clone(),
        api.event_buses.clone(),
        command,
        after,
        step,
        poll,
    )
    .await
}

#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    #[error("command not found")]
    CommandNotFound,
    #[error(transparent)]
    Storage(#[from] DataError),
    #[error(transparent)]
    Listing(#[from] std::io::Error),
    #[error(transparent)]
    Path(#[from] crate::data::fs::command_outputs::OutputPathError),
}
fn output_dir(api: &WorkerApi, id: &CommandId) -> Result<PathBuf, OutputError> {
    let command = commands_get(api, id)?.ok_or(OutputError::CommandNotFound)?;
    Ok(api
        .paths
        .command_output_dir(&command.session_id, id.as_str()))
}
pub fn commands_outputs(
    api: &WorkerApi,
    id: &CommandId,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<crate::data::fs::command_outputs::OutputListing, OutputError> {
    Ok(crate::data::fs::command_outputs::list_output_dir(
        &output_dir(api, id)?,
        cancelled,
    )?)
}
pub fn commands_output(
    api: &WorkerApi,
    id: &CommandId,
    path: &str,
) -> Result<Option<crate::data::fs::command_outputs::OpenedOutput>, OutputError> {
    Ok(crate::data::fs::command_outputs::open_output_file(
        &output_dir(api, id)?,
        path,
    )?)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirKind {
    Allow,
    Root,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Workdir {
    pub path: PathBuf,
    pub kind: WorkdirKind,
}
pub fn workdirs(api: &WorkerApi) -> Vec<Workdir> {
    let live = api.live_config.read().expect("worker config lock");
    let (allow, roots) = live
        .as_ref()
        .map(|c| {
            (
                c.worker_push_work_dirs()
                    .into_iter()
                    .map(PathBuf::from)
                    .collect(),
                c.worker_push_work_dir_roots()
                    .into_iter()
                    .map(PathBuf::from)
                    .collect(),
            )
        })
        .unwrap_or_else(|| (api.workdirs.clone(), api.workdir_roots.clone()));
    allow
        .into_iter()
        .map(|path| Workdir {
            path,
            kind: WorkdirKind::Allow,
        })
        .chain(roots.into_iter().map(|path| Workdir {
            path,
            kind: WorkdirKind::Root,
        }))
        .collect()
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueueRecord {
    pub command_id: CommandId,
    pub subcommand: String,
    #[serde(default)]
    pub args: serde_json::Value,
    pub status: crate::data::command_status::CommandStatus,
    #[serde(default, with = "crate::data::wire::opt_timestamp")]
    pub queued_at: Option<awman_time::DateTime<awman_time::Utc>>,
    #[serde(default, with = "crate::data::wire::opt_timestamp")]
    pub started_at: Option<awman_time::DateTime<awman_time::Utc>>,
    #[serde(default, with = "crate::data::wire::opt_timestamp")]
    pub finished_at: Option<awman_time::DateTime<awman_time::Utc>>,
    pub position: Option<i64>,
    pub worker_id: Option<String>,
    pub exit_code: Option<i32>,
    #[serde(deserialize_with = "stored_labels")]
    pub labels: crate::data::fs::api_labels::Labels,
}

pub fn stored_labels<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<crate::data::fs::api_labels::Labels, D::Error> {
    use serde::Deserialize;
    std::collections::BTreeMap::<String, String>::deserialize(d)
        .map(crate::data::fs::api_labels::Labels::from_stored)
}

/// A command's place in the worker's one job model (WI 0143).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandJob {
    pub origin: Option<crate::data::worker::JobOrigin>,
    pub outputs_mounted: Option<bool>,
}
/// The job side tables beside the command rows (created on first use).
pub fn job_store(api: &WorkerApi) -> Result<crate::data::worker::job_store::JobStore, DataError> {
    crate::data::worker::job_store::JobStore::open(api.store.clone())
}
pub fn commands_job(api: &WorkerApi, id: &str) -> Result<CommandJob, DataError> {
    let jobs = job_store(api)?;
    Ok(CommandJob {
        origin: jobs.get(id)?.map(|(origin, _)| origin),
        outputs_mounted: jobs.outputs_mounted(id)?,
    })
}
/// Pushed jobs now running and queued (`/v1/status` `worker.push`). A row
/// with no recorded origin has not been taken by a lease runner, so it is a
/// pushed command.
pub fn push_status(api: &WorkerApi) -> Result<PushStatus, DataError> {
    let jobs = job_store(api)?;
    let pulled: std::collections::HashSet<String> = jobs
        .command_ids(crate::data::worker::JobClass::Pull)?
        .into_iter()
        .collect();
    let count = |status| -> Result<usize, DataError> {
        Ok(api
            .store
            .list_commands_filtered(&CommandListFilter {
                status: Some(status),
                session_id: None,
                labels: &[],
                limit: i64::MAX,
            })?
            .iter()
            .filter(|row| !pulled.contains(&row.id))
            .count())
    };
    Ok(PushStatus {
        running: count(crate::data::command_status::CommandStatus::Running)?,
        queued: count(crate::data::command_status::CommandStatus::Queued)?,
    })
}
/// `worker.push` in `/v1/status`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PushStatus {
    pub running: usize,
    pub queued: usize,
}

/// `GET /v1/worker/sessions/{id}/agent-capabilities` (WI 0070): the
/// admitted session's adapter declarations on this daemon's runtime. Never
/// launches or contacts a provider; support fields stay `null` until a
/// launch observes them. `None` when the session is unknown.
pub async fn sessions_agent_capabilities(
    api: &WorkerApi,
    id: &WorkerSessionId,
) -> Option<crate::data::wire::List<crate::data::automation_records::AutomationCapabilities>> {
    let session = api.sessions.get_by_key(id.as_str())?;
    let session = session.read().await.clone();
    Some(crate::data::wire::List {
        items: crate::command::automation::capabilities::agent_capabilities(
            &session,
            api.engines.runtime.runtime_name(),
        ),
        next_cursor: None,
    })
}

/// `GET /v1/worker/commands/{id}/turns` (WI 0070): the command's turn
/// records, ascending command-wide ordinals, pending results included.
/// `Ok(None)` when the command is unknown.
pub fn commands_turns(
    api: &WorkerApi,
    id: &CommandId,
    query: &crate::data::wire::ListQuery,
) -> Result<Option<crate::data::wire::List<crate::data::automation_records::TurnRecord>>, DataError>
{
    if api.store.get_command(id.as_str())?.is_none() {
        return Ok(None);
    }
    let store = crate::data::automation_store::AutomationStore::from_store(&api.store);
    let page = store.list_turns(id, query.cursor.as_deref(), query.limit)?;
    Ok(Some(crate::data::wire::List {
        items: page.items,
        next_cursor: page.next_cursor,
    }))
}

fn credential_host(
    api: &WorkerApi,
    command: &CommandId,
) -> Result<crate::command::automation::controller::AutomationHost, &'static str> {
    let store = crate::data::automation_store::AutomationStore::open(api.store.clone())
        .map_err(|_| "credential_update_failed")?;
    let execution = store
        .current_execution(command)
        .map_err(|_| "not_found")?
        .ok_or("not_found")?;
    let owner = crate::command::automation::controller::local_owner_key(&api.paths.db_path());
    if execution.owner_key != owner {
        return Err("not_found");
    }
    // The durable row was admitted by this daemon. The data-home owner is
    // checked against the live binding too; no network principal reaches it.
    Ok(crate::command::automation::controller::AutomationHost {
        store,
        command_id: command.clone(),
        attempt: execution.attempt,
        owner_key: execution.owner_key,
        events: None,
        finished: None,
    })
}
pub fn credentials_update(
    api: &WorkerApi,
    viewer: &crate::data::terminal::ViewerIdentity,
    command: &CommandId,
    request: crate::data::credential_update::CredentialUpdateRequest,
    _grant_epoch: Option<u64>,
) -> Result<crate::data::credential_update::CredentialUpdateOperation, &'static str> {
    if !crate::command::automation::controller::is_local_owner(viewer) {
        return Err("forbidden");
    }
    let host = credential_host(api, command)?;
    crate::command::automation::controller::global().stage_update(viewer, &host, request, None)
}
pub fn credentials_get(
    api: &WorkerApi,
    viewer: &crate::data::terminal::ViewerIdentity,
    command: &CommandId,
    request: uuid::Uuid,
) -> Result<Option<crate::data::credential_update::CredentialUpdateOperation>, &'static str> {
    if !crate::command::automation::controller::is_local_owner(viewer) {
        return Err("forbidden");
    }
    let host = credential_host(api, command)?;
    host.store
        .get_credential_update(&host.owner_key, command, request)
        .map_err(|_| "credential_update_failed")
}

/// Owner-only effective projection, including ordinary profile executions.
/// No secret source is read and no slot is allocated by discovery.
pub fn credentials_snapshot(
    api: &WorkerApi,
    viewer: &crate::data::terminal::ViewerIdentity,
    command: &CommandId,
) -> Result<Option<crate::data::credential_update::OwnedExecutionSnapshot>, DataError> {
    if !crate::command::automation::controller::is_local_owner(viewer) {
        return Ok(None);
    }
    let store = crate::data::automation_store::AutomationStore::open(api.store.clone())?;
    let owner = crate::command::automation::controller::local_owner_key(&api.paths.db_path());
    store.owned_execution_snapshot(&owner, command)
}
