//! Keeps stopping the containers of commands with a cleanup row until the
//! runtime confirms that they are gone, then runs what waited for that.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{id_of, outcome::PULLED};
use crate::command::{
    automation::ExecutionController,
    commands::{
        api_server::{
            cancel::TokenRegistry, owned_runtime::CommandContainers, ApiSessionLifecycle,
        },
        launch_policy::profile_recovery::ProfileRecovery,
    },
    error::CommandError,
};
use crate::data::{
    api_lifecycle_store::CommandLifecycleStore,
    automation_store::AutomationStore,
    command_cleanups::{CleanupReason, CommandCleanup, CommandCleanupStore},
    error::DataError,
    fs::{
        api_db::{CommandRecord, SqliteSessionStore},
        api_paths::ApiPaths,
    },
    ids::{CommandId, ExecutionId},
    session_manager::SessionManager,
    worker::{lease_store::LeaseStore, paths::try_lease_owner, LeaseState},
};
use crate::engine::agent_runtime::{AgentRuntimeEngine, StopRequest};

/// How often the rows are read. Another process can add one.
const TICK: Duration = Duration::from_millis(250);
/// The wait after a failed try. It doubles up to [`LONGEST_WAIT`].
const FIRST_WAIT: Duration = Duration::from_secs(1);
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// A `docker run` that outlived awman can create its container after the
/// containers were listed, so they are listed again this much later.
const LIST_AGAIN_AFTER: Duration = Duration::from_secs(1);
/// For one try with a kill, the listing included.
const KILL_BUDGET: Duration = Duration::from_secs(20);
/// What a start waits for the cleanups, whatever the runtime does.
const START_WAIT: Duration = Duration::from_secs(2);

/// Runs the teardown that a cancelled workflow still owes.
#[async_trait::async_trait]
pub trait CancelledTeardown: Send + Sync {
    /// Does nothing for a command that owes none. Only called once the
    /// command's containers are confirmed gone.
    async fn finish(&self, command: &CommandId) -> Result<(), CommandError>;
}

/// Knows which commands something still runs, in this process or another.
#[derive(Clone)]
pub(super) struct CommandOwners {
    store: Arc<SqliteSessionStore>,
    leases: LeaseStore,
    data_root: std::path::PathBuf,
    cancels: Arc<TokenRegistry>,
}

impl CommandOwners {
    pub(super) fn new(
        store: Arc<SqliteSessionStore>,
        paths: &ApiPaths,
        cancels: Arc<TokenRegistry>,
    ) -> Result<Self, DataError> {
        Ok(Self {
            leases: LeaseStore::open(store.clone())?,
            data_root: paths.data_paths().root().to_path_buf(),
            store,
            cancels,
        })
    }

    /// Whether the owner of a `running` command is gone. Only asked while
    /// this process runs no pushed command.
    pub(super) fn is_left_behind(&self, command: &CommandRecord) -> Result<bool, DataError> {
        if command.worker_id.as_deref() != Some(PULLED) {
            return Ok(true);
        }
        if let Some(lease) = self.leases.for_job(&command.id)? {
            return Ok(try_lease_owner(&self.data_root, &lease.id)?.is_some());
        }
        // An automation run in the foreground. One that has not reserved its
        // execution yet can't be told from one that never will.
        let automation = AutomationStore::from_store(&self.store);
        match automation.current_execution(&id_of(command))? {
            Some(execution) => Ok(!live(&automation, &execution.execution_id)?),
            None => Ok(false),
        }
    }

    /// Whether something could still launch a container for `command`.
    fn may_launch(&self, command: &CommandId) -> Result<bool, DataError> {
        if self.cancels.is_owned(command.as_str()) {
            return Ok(true);
        }
        if let Some(lease) = self.leases.for_job(command.as_str())? {
            if LeaseState::ACTIVE.contains(&lease.state)
                && try_lease_owner(&self.data_root, &lease.id)?.is_none()
            {
                return Ok(true);
            }
        }
        let automation = AutomationStore::from_store(&self.store);
        for execution in CommandCleanupStore::new(self.store.clone()).executions(command)? {
            if live(&automation, &execution)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn live(store: &AutomationStore, execution: &ExecutionId) -> Result<bool, DataError> {
    ExecutionController::is_live(store, execution).map_err(DataError::Other)
}

/// What the tries for one row have shown so far.
#[derive(Default)]
struct Progress {
    trying: bool,
    not_before: Option<Instant>,
    /// Doubles with every failed try.
    wait: Option<Duration>,
    tried: bool,
    /// When a try first left no container.
    gone_since: Option<Instant>,
}

enum Tried {
    /// The runtime confirmed it, and nothing here can launch another one.
    Gone {
        found: usize,
    },
    /// Nothing is left, but the command's own code still runs.
    StillRuns,
    NotConfirmed(String),
}

/// What [`ContainerCleanups`] works with: the parts of the daemon.
pub struct CleanupParts {
    pub store: Arc<SqliteSessionStore>,
    pub lifecycle_store: CommandLifecycleStore,
    pub lifecycle: ApiSessionLifecycle,
    pub sessions: Arc<SessionManager>,
    pub runtime: Arc<dyn AgentRuntimeEngine>,
    pub paths: ApiPaths,
    pub cancels: Arc<TokenRegistry>,
    pub teardown: Arc<dyn CancelledTeardown>,
    /// Publishes or refuses the history of a lost run, and frees its profile.
    pub profiles: ProfileRecovery,
}

pub struct ContainerCleanups {
    rows: CommandCleanupStore,
    owners: CommandOwners,
    parts: CleanupParts,
    progress: Mutex<HashMap<CommandId, Progress>>,
}

impl ContainerCleanups {
    pub fn new(parts: CleanupParts) -> Result<Arc<Self>, DataError> {
        Ok(Arc::new(Self {
            rows: CommandCleanupStore::new(parts.store.clone()),
            owners: CommandOwners::new(parts.store.clone(), &parts.paths, parts.cancels.clone())?,
            parts,
            progress: Default::default(),
        }))
    }

    /// Run until `stop`. The rows outlive it.
    pub fn spawn(self: &Arc<Self>, stop: CancellationToken) -> tokio::task::JoinHandle<()> {
        tokio::spawn(self.clone().run(stop))
    }

    /// Give the cleanups of a start a moment, so that what waits for them is
    /// normally done when the daemon answers.
    pub async fn wait_at_start(&self) {
        let until = Instant::now() + START_WAIT;
        while Instant::now() < until && self.rows.count().is_ok_and(|rows| rows > 0) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn run(self: Arc<Self>, stop: CancellationToken) {
        let mut tries = JoinSet::new();
        loop {
            match self.rows.list() {
                Ok(rows) => {
                    for row in self.due(rows) {
                        tries.spawn(self.clone().try_once(row));
                    }
                }
                Err(error) => tracing::error!(%error, "Failed to read the pending cleanups"),
            }
            while tries.try_join_next().is_some() {}
            tokio::select! { biased; _ = stop.cancelled() => break, _ = tokio::time::sleep(TICK) => {} }
        }
        tries.shutdown().await;
    }

    /// The rows to try now, marked as being tried.
    fn due(&self, rows: Vec<CommandCleanup>) -> Vec<CommandCleanup> {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        progress.retain(|id, p| p.trying || rows.iter().any(|row| &row.command_id == id));
        rows.into_iter()
            .filter(|row| {
                let p = progress.entry(row.command_id.clone()).or_default();
                let due = !p.trying && p.not_before.is_none_or(|at| at <= Instant::now());
                p.trying |= due;
                due
            })
            .collect()
    }

    fn update<T>(&self, id: &CommandId, change: impl FnOnce(&mut Progress) -> T) -> T {
        let mut progress = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        change(progress.entry(id.clone()).or_default())
    }

    async fn try_once(self: Arc<Self>, row: CommandCleanup) {
        /// Also ends a try that panics.
        struct Trying<'a>(&'a ContainerCleanups, &'a CommandId);
        impl Drop for Trying<'_> {
            fn drop(&mut self) {
                self.0.update(self.1, |p| p.trying = false);
            }
        }
        let id = &row.command_id;
        let _trying = Trying(&self, id);
        let restart = row.reason == CleanupReason::Restart;
        let first = !self.update(id, |p| std::mem::replace(&mut p.tried, true));
        // The agent of a run that awman gave up itself had its grace.
        let graceful = first && restart && row.attempts == 0;
        let tried = self
            .stop(&row, graceful)
            .await
            .unwrap_or_else(|error| Tried::NotConfirmed(error.to_string()));
        let now = Instant::now();
        let gone = match tried {
            Tried::Gone { found } => self.update(id, |p| {
                if found > 0 {
                    p.gone_since = Some(now);
                }
                let since = *p.gone_since.get_or_insert(now);
                p.not_before = Some(now + LIST_AGAIN_AFTER);
                !restart || (found == 0 && now >= since + LIST_AGAIN_AFTER)
            }),
            Tried::StillRuns => self.update(id, |p| {
                p.gone_since = None;
                p.not_before = Some(now + TICK);
                false
            }),
            Tried::NotConfirmed(error) => {
                tracing::warn!(command_id = %id, %error, "A command's containers are not confirmed gone");
                self.update(id, |p| {
                    let wait = p.wait.map_or(FIRST_WAIT, |w| (w * 2).min(LONGEST_WAIT));
                    p.gone_since = None;
                    p.wait = Some(wait);
                    p.not_before = Some(now + wait);
                });
                if let Err(error) = self.rows.try_failed(id, &error) {
                    tracing::error!(command_id = %id, %error, "Failed to record a cleanup");
                }
                return;
            }
        };
        if let Err(error) = self.rows.stopped(id) {
            tracing::error!(command_id = %id, %error, "Failed to record a cleanup");
            return;
        }
        if gone {
            self.finish(&row).await;
        }
    }

    async fn stop(&self, row: &CommandCleanup, graceful: bool) -> Result<Tried, CommandError> {
        let id = &row.command_id;
        // Asked before the containers are listed: a command that ends in
        // between has launched its last one.
        let may_launch = self.owners.may_launch(id)?;
        let mut containers =
            CommandContainers::of(id.as_str()).with_executions(self.rows.executions(id)?);
        // A command whose lease has ended gets no teardown either.
        if may_launch && row.reason != CleanupReason::LeaseEnded {
            containers = containers.agents_only();
        }
        let request = if graceful {
            StopRequest::graceful()
        } else {
            StopRequest::kill(KILL_BUDGET)
        };
        let stops = containers.stop(self.parts.runtime.clone(), request).await?;
        Ok(if !stops.not_confirmed.is_empty() {
            Tried::NotConfirmed(stops.not_confirmed.join("; "))
        } else if may_launch {
            Tried::StillRuns
        } else {
            Tried::Gone { found: stops.gone }
        })
    }

    /// The command's containers are gone. Its row goes last, so a stop of
    /// awman in between repeats this.
    async fn finish(&self, row: &CommandCleanup) {
        let id = &row.command_id;
        if let Err(error) = self.parts.teardown.finish(id).await {
            tracing::error!(command_id = %id, %error, "The teardown of a cancelled command failed; the next start tries it again");
        }
        if let Err(error) = self.executions_gone(row).await {
            tracing::warn!(command_id = %id, %error, "The settings profile of an ended run is not released yet");
        }
        if let Err(error) = self.rows.confirmed_gone(id) {
            tracing::error!(command_id = %id, %error, "Failed to record a cleanup");
            return;
        }
        tracing::info!(command_id = %id, "A command's containers are confirmed gone");
        if let Err(error) = self
            .parts
            .lifecycle
            .after_command(&self.parts.lifecycle_store, &row.session_id, id)
            .await
        {
            tracing::error!(session_id = %row.session_id, %error, "Failed to finish closing session");
        }
    }

    /// The containers of the command's agent executions are confirmed gone:
    /// release the settings profiles that they used.
    async fn executions_gone(&self, row: &CommandCleanup) -> Result<(), CommandError> {
        let executions = self.rows.executions(&row.command_id)?;
        if executions.is_empty() {
            return Ok(());
        }
        let automation = AutomationStore::from_store(&self.parts.store);
        for execution in &executions {
            automation.finish_profile_cleanup(execution, true)?;
        }
        if let Some(session) = self.parts.sessions.get_by_key(&row.session_id) {
            let session = session.read().await.clone();
            for execution in &executions {
                let outcome = self
                    .parts
                    .profiles
                    .recover_lost_run(&session, execution)
                    .await?;
                tracing::info!(command_id = %row.command_id, %execution, ?outcome, "Recovered the settings profile of a lost run");
            }
            self.parts.profiles.reconcile_repository(&session).await?;
        }
        Ok(())
    }
}
