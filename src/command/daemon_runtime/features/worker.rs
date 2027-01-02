//! Worker shared handles and the supervised push pool.
use crate::command::commands::api_server::{
    cancel::TokenRegistry,
    owned_runtime::{CommandContainers, CommandStops},
    queue_worker::{ApiCommandFrontendFactory, QueueWorker, QueueWorkerDeps},
};
use crate::command::daemon_api::worker::WorkerApi;
use crate::command::recovery::UnfinishedWork;
use crate::data::{
    command_cleanups::{CleanupReason, CommandCleanupStore},
    config::daemon::WorkerSettings,
    daemon_state::*,
};
use crate::engine::{
    agent_runtime::StopRequest,
    daemon::{core::Core, feature::*},
    error::EngineError,
};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
pub struct WorkerShared {
    pub api: Arc<WorkerApi>,
    pub command_cancels: Arc<TokenRegistry>,
    pub recovery: Arc<crate::command::recovery::RestartRecovery>,
}
impl std::ops::Deref for WorkerShared {
    type Target = WorkerApi;
    fn deref(&self) -> &WorkerApi {
        &self.api
    }
}
impl WorkerShared {
    pub fn cancel_all(&self) -> Result<Vec<String>, crate::command::error::CommandError> {
        let mut ids = Vec::new();
        for status in [
            crate::data::command_status::CommandStatus::Queued,
            crate::data::command_status::CommandStatus::Running,
        ] {
            for row in
                self.store
                    .list_commands_filtered(&crate::data::fs::api_db::CommandListFilter {
                        status: Some(status),
                        session_id: None,
                        labels: &[],
                        limit: i64::MAX,
                    })?
            {
                self.canceller.cancel(&row.id)?;
                ids.push(row.id);
            }
        }
        Ok(ids)
    }
}
pub struct WorkerFeature<F: ApiCommandFrontendFactory + 'static> {
    pull: std::sync::OnceLock<Arc<crate::command::worker::PullController<F>>>,
    shared: Arc<WorkerShared>,
    factory: Arc<F>,
    settings_tx: watch::Sender<WorkerSettings>,
    stop: Mutex<Option<CancellationToken>>,
    done: Mutex<Option<CancellationToken>>,
    pool_abort: Mutex<Option<tokio::task::AbortHandle>>,
    aborts: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
}
impl<F: ApiCommandFrontendFactory + 'static> WorkerFeature<F> {
    pub fn new(shared: Arc<WorkerShared>, factory: F, settings: WorkerSettings) -> Arc<Self> {
        let (settings_tx, _) = watch::channel(settings);
        Arc::new(Self {
            pull: Default::default(),
            shared,
            factory: Arc::new(factory),
            settings_tx,
            stop: Mutex::new(None),
            done: Mutex::new(None),
            pool_abort: Mutex::new(None),
            aborts: Arc::new(Mutex::new(Vec::new())),
        })
    }
    pub fn pull_handle(
        &self,
        core: &Core,
    ) -> Result<Arc<dyn crate::command::daemon_api::worker_pull::PullHandle>, EngineError> {
        let controller = if let Some(controller) = self.pull.get() {
            controller.clone()
        } else {
            let controller = crate::command::worker::PullController::new(
                self.shared.clone(),
                self.factory.clone(),
                core,
            )?;
            let _ = self.pull.set(controller.clone());
            controller
        };
        Ok(Arc::new(crate::command::worker::PullHandleAdapter(
            controller,
        )))
    }
    pub fn apply_settings(&self, s: WorkerSettings) {
        self.settings_tx.send_replace(s);
    }
}
#[async_trait::async_trait]
impl<F: ApiCommandFrontendFactory + 'static> DaemonFeature for WorkerFeature<F> {
    fn name(&self) -> FeatureName {
        FeatureName::Worker
    }
    async fn start(&self, core: &Core) -> Result<FeatureTask, EngineError> {
        {
            let _tasks = self.shared.task_handles.lock().await;
            self.shared
                .setup_stopping
                .store(false, std::sync::atomic::Ordering::Release);
        }
        if let Err(error) = self.shared.store.fail_lost_snapshots() {
            tracing::error!(%error, "Failed to end the snapshots of an earlier run");
        }
        let lifecycle = self.shared.lifecycle();
        let deleted = tokio::task::spawn_blocking(move || lifecycle.delete_private_directories());
        if let Ok(Err(error)) = deleted.await {
            tracing::error!(%error, "Failed to look for private Git directories of an earlier run");
        }
        self.shared.snapshots.gate.start();
        self.pull_handle(core)?;
        let pull = self.pull.get().expect("pull initialized").clone();
        let stop = CancellationToken::new();
        *self.stop.lock().unwrap() = Some(stop.clone());
        let done = CancellationToken::new();
        *self.done.lock().unwrap() = Some(done.clone());
        let done_guard = done.drop_guard();
        let shared = self.shared.clone();
        let factory = self.factory.clone();
        let mut settings = self.settings_tx.subscribe();
        let executor = core.executor().clone();
        let aborts = self.aborts.clone();
        let task = tokio::spawn(async move {
            let _done = done_guard;
            let _stop_children = stop.clone().drop_guard();
            // An earlier start's leases end first: recovery must not race an
            // owner that still runs. It waits for no runtime and no server.
            pull.stop_now().await;
            shared.recovery.recover()?;
            let pull_task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
                pull.run_until(stop.clone()),
            ));
            // If the pool is aborted, AbortOnDrop only requests cancellation.
            // Track the pull loop too so stop_now waits for its state to drop.
            aborts
                .lock()
                .unwrap()
                .push(pull_task.as_ref().abort_handle());
            let mut workers: Vec<(CancellationToken, WorkerTask)> = Vec::new();
            loop {
                if stop.is_cancelled() {
                    break;
                }
                if pull_task.as_ref().is_finished() {
                    let result = pull_task.await;
                    for (token, _) in &workers {
                        token.cancel();
                    }
                    for (_, job) in workers {
                        let _ = job.await;
                    }
                    return match result {
                        Ok(Err(error)) => Err(error),
                        Err(error) => Err(EngineError::Other(error.to_string())),
                        Ok(Ok(())) => {
                            Err(EngineError::Other("pull worker exited unexpectedly".into()))
                        }
                    };
                }
                aborts.lock().unwrap().retain(|task| !task.is_finished());
                // Worker panics are feature crashes, never silently lost capacity.
                let mut index = 0;
                while index < workers.len() {
                    if workers[index].1.is_finished() {
                        let (token, job) = workers.remove(index);
                        if let Err(e) = job.await {
                            for (stop, _) in &workers {
                                stop.cancel();
                            }
                            for (_, job) in workers {
                                let _ = job.await;
                            }
                            return Err(EngineError::Other(e.to_string()));
                        }
                        if !token.is_cancelled() {
                            return Err(EngineError::Other(
                                "queue worker exited unexpectedly".into(),
                            ));
                        }
                    } else {
                        index += 1;
                    }
                }
                let s = settings.borrow_and_update().clone();
                let target = if s.push_enabled {
                    s.max_concurrent_jobs
                } else {
                    0
                };
                let active = workers.iter().filter(|(t, _)| !t.is_cancelled()).count();
                for (token, _) in workers
                    .iter()
                    .rev()
                    .filter(|(t, _)| !t.is_cancelled())
                    .take(active.saturating_sub(target))
                {
                    token.cancel();
                }
                for _ in workers.len()..target {
                    let token = stop.child_token();
                    let worker = queue_worker(&shared, &factory).with_executor(executor.clone());
                    let task = tokio::spawn(worker.run_until(token.clone()));
                    aborts.lock().unwrap().push(task.abort_handle());
                    workers.push((token, WorkerTask(task)));
                }
                tokio::select! { biased; _=stop.cancelled()=>break, result=settings.changed()=>if result.is_err() { break; }, _=tokio::time::sleep(std::time::Duration::from_millis(100))=>{} }
            }
            for (token, _) in &workers {
                token.cancel();
            }
            for (_, job) in workers {
                job.await.map_err(|e| EngineError::Other(e.to_string()))?;
            }
            pull_task
                .await
                .map_err(|error| EngineError::Other(error.to_string()))??;
            Ok(())
        });
        *self.pool_abort.lock().unwrap() = Some(task.abort_handle());
        Ok(task)
    }
    async fn drain(&self) {
        // Repeating a release is safe, and a snapshot that isn't stored then
        // fails, so stopping never waits for a remote.
        self.shared.snapshots.stop();
        if let Some(stop) = self.stop.lock().unwrap().take() {
            stop.cancel();
        }
        let done = self.done.lock().unwrap().clone();
        if let Some(done) = done {
            done.cancelled().await;
        }
        if let Some(pull) = self.pull.get() {
            pull.finish_recovery_cleanup().await;
        }
    }
    async fn stop_now(&self) {
        self.shared.snapshots.stop();
        if let Some(stop) = self.stop.lock().unwrap().take() {
            stop.cancel();
        }
        if let Some(pull) = self.pull.get() {
            pull.cancel_for_shutdown();
        }
        let setup_tasks = {
            let mut tasks = self.shared.task_handles.lock().await;
            self.shared
                .setup_stopping
                .store(true, std::sync::atomic::Ordering::Release);
            std::mem::take(&mut *tasks)
        };
        self.shared.setup_cancels.cancel_all();
        if let Err(e) = self.shared.cancel_all() {
            tracing::error!(%e,"failed to cancel worker jobs");
        }
        let stops = self.shared.command_cancels.cancel_all().into_iter().map(|id| async move {
            // A cancelled workflow may already be in its teardown.
            let stopped = CommandContainers::of(&id)
                .agents_only()
                .stop(self.shared.engines.runtime.clone(), StopRequest::graceful())
                .await
                .and_then(CommandStops::into_result);
            if let Err(error) = stopped {
                tracing::error!(%error, %id, "failed to stop cancelled command containers");
                let command = crate::data::ids::CommandId::parse(&id).expect("persisted command id");
                if let Err(error) = CommandCleanupStore::new(self.shared.store.clone())
                    .insert(&command, CleanupReason::StopNotConfirmed)
                {
                    tracing::error!(%error, %id, "failed to record the cleanup of a stopped command");
                }
            }
            self.shared.command_cancels.unregister(&id);
        });
        futures_util::future::join_all(stops).await;
        if let Some(pull) = self.pull.get() {
            pull.stop_now().await;
        }

        for task in &setup_tasks {
            task.abort();
        }
        // Aborting schedules destruction; it does not release SQLite/files
        // synchronously. Join setup tasks before reporting shutdown complete.
        for task in setup_tasks {
            if let Err(error) = task.await {
                tracing::error!(%error, "session setup task failed while stopping");
            }
        }
        if let Some(task) = self.pool_abort.lock().unwrap().take() {
            task.abort();
        }
        self.drain().await;
        // The pool owns the worker JoinHandles. Once it has stopped, wait
        // for its aborted push workers and pull loop to drop their state too.
        // Collect after stopping the pool so no child can be added behind this list.
        let workers = std::mem::take(&mut *self.aborts.lock().unwrap());
        for task in &workers {
            task.abort();
        }
        while workers.iter().any(|task| !task.is_finished()) {
            tokio::task::yield_now().await;
        }
    }
    fn status(&self) -> FeatureStatus {
        let queued = self
            .shared
            .store
            .list_commands_filtered(&crate::data::fs::api_db::CommandListFilter {
                status: Some(crate::data::command_status::CommandStatus::Queued),
                session_id: None,
                labels: &[],
                limit: i64::MAX,
            })
            .unwrap_or_default();
        FeatureStatus {
            running: self.shared.store.count_running_commands().unwrap_or(0) as usize,
            queued: queued.len(),
            oldest_queued_age: queued
                .iter()
                .filter_map(|r| {
                    r.queued_at
                        .as_deref()
                        .and_then(|t| awman_time::DateTime::parse_from_rfc3339(t).ok())
                })
                .min()
                .and_then(|t| {
                    (awman_time::Utc::now() - t.with_timezone(&awman_time::Utc))
                        .to_std()
                        .ok()
                }),
            detail: None,
        }
    }
    fn share(&self) -> usize {
        self.settings_tx.borrow().max_concurrent_jobs
    }
}

fn queue_worker<F: ApiCommandFrontendFactory + 'static>(
    shared: &Arc<WorkerShared>,
    factory: &Arc<F>,
) -> QueueWorker<F> {
    QueueWorker::new(
        format!("worker-{}", uuid::Uuid::new_v4()),
        QueueWorkerDeps {
            store: shared.store.clone(),
            engines: shared.engines.clone(),
            sessions: shared.sessions.clone(),
            event_buses: shared.event_buses.clone(),
            paths: shared.paths.clone(),
            frontend_factory: factory.clone(),
            lifecycle: shared.lifecycle(),
            lifecycle_store: shared.lifecycle_store.clone(),
            cancels: shared.command_cancels.clone(),
        },
    )
    .with_daemon_settings(live_daemon_settings(shared.clone()))
    .with_snapshots(shared.snapshots.clone())
    .with_leases(shared.leases.clone())
}

#[async_trait::async_trait]
impl<F: ApiCommandFrontendFactory + 'static> UnfinishedWork for WorkerFeature<F> {
    async fn finish_teardown(
        &self,
        command: &crate::data::ids::CommandId,
    ) -> Result<(), crate::command::error::CommandError> {
        queue_worker(&self.shared, &self.factory)
            .finish_cancelled_teardown(command)
            .await
    }

    async fn finish_push(
        &self,
        command: &crate::data::ids::CommandId,
        access: crate::command::commands::api_server::queue_worker::CloneAccess,
    ) -> Result<bool, crate::command::error::CommandError> {
        queue_worker(&self.shared, &self.factory)
            .finish_recovered_push(command, access)
            .await
    }
}

/// A panicking pool cannot detach children that keep claiming commands.
struct WorkerTask(tokio::task::JoinHandle<()>);
impl WorkerTask {
    fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}
impl std::future::Future for WorkerTask {
    type Output = Result<(), tokio::task::JoinError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}
impl Drop for WorkerTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The worker's live `daemon` settings (WI 0141): interaction and
/// `daemon.terminal.{cols,rows}` are read when each command starts, so a
/// reload applies to the next spawn and running terminals keep their size.
pub(crate) fn live_daemon_settings(
    shared: Arc<WorkerShared>,
) -> crate::command::commands::api_server::queue_worker::DaemonSettingsSource {
    Arc::new(move || {
        let live = shared.live_config.read().expect("worker config lock");
        match live.as_ref() {
            Some(config) => config.daemon(),
            None => crate::data::config::daemon::DaemonSettings::from_merged(
                &shared
                    .engines
                    .global_config
                    .daemon
                    .clone()
                    .unwrap_or_default(),
            ),
        }
    })
}
