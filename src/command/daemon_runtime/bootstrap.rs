//! One-time construction and runtime admission.
use super::{
    features::{
        engine::EngineFeature,
        squad::SquadFeature,
        worker::{WorkerFeature, WorkerShared},
    },
    network::{self, ListenerStatus, ListenersDesired, NetworkControl},
    DaemonRuntime,
};
use crate::command::{
    commands::{
        api_server::{
            queue_worker::ApiCommandFrontendFactory, runtime::WorkerServices, WorkerConfig,
        },
        squad::runtime_guard::require_container_tier,
    },
    dispatch::Engines,
    error::CommandError,
    recovery::{CleanupParts, ContainerCleanups},
    session_leases::{LeaseParts, SessionLeases},
};
use crate::data::{
    config::{env::EnvSnapshot, EffectiveConfig},
    daemon_state::{EnabledBy, FeatureName},
    fs::{prerequisite_grants::PrerequisiteGrantStore, DataPaths},
};
use crate::engine::{
    auth::api_keys::ApiKeyStore,
    daemon::{
        core::{Core, CoreDeps, TerminalHub},
        feature_supervisor::FeatureSupervisor,
        DaemonClaim, DaemonGuard,
    },
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, RwLock},
};
pub struct DaemonBootstrap<F: ApiCommandFrontendFactory + 'static> {
    pub env: EnvSnapshot,
    pub set: crate::data::config::overrides::ConfigOverrides,
    pub push_frontend_factory: F,
    pub terminal_hub: Arc<TerminalHub>,
    /// How engine-hosted commands word ready summaries and tables (the
    /// TUI's, so a daemon-backed TUI reads exactly like the builtin one).
    pub engine_presentation: Arc<dyn crate::command::instance::frontend::InstancePresentation>,
}
impl DaemonRuntime {
    pub async fn bootstrap<F: ApiCommandFrontendFactory + 'static>(
        b: DaemonBootstrap<F>,
    ) -> Result<(Arc<Self>, DaemonClaim), CommandError> {
        Self::bootstrap_with_engine_factory(b, Engines::for_process_config).await
    }

    /// Construct once from effective startup config. The injected factory is
    /// also used by embedded hosts; it must honor the configured backend.
    pub async fn bootstrap_with_engine_factory<F: ApiCommandFrontendFactory + 'static>(
        b: DaemonBootstrap<F>,
        factory: impl FnOnce(&EffectiveConfig) -> Result<Engines, crate::engine::error::EngineError>,
    ) -> Result<(Arc<Self>, DaemonClaim), CommandError> {
        let config = Engines::resolve_process_config(b.env.clone(), b.set.clone())?;
        let engines = factory(&config)?;
        Engines::check_runtime_identity(&engines.process_binding(), engines.runtime.as_ref())?;
        engines.validate_process_config(&config)?;
        let settings = config.daemon();
        if !settings.squad.enabled && !settings.worker.enabled && !settings.engine.enabled {
            return Err(CommandError::DaemonNoFeatures);
        }
        if settings.squad.enabled || settings.worker.enabled {
            require_container_tier(&engines)?;
        }
        let data_paths = DataPaths::from_env(&b.env)?;
        let guard = DaemonGuard::new(data_paths.daemon());
        let claim = guard.acquire(std::process::id()).map_err(|e| match e {
            crate::engine::daemon::AcquireError::AlreadyRunning { pid } => {
                CommandError::DaemonAlreadyRunning { pid }
            }
            other => CommandError::from(other.into_engine_error()),
        })?;
        let result = Self::build_claimed(b, engines, config, guard).await;
        match result {
            Ok(runtime) => Ok((runtime, claim)),
            Err(error) => {
                let process =
                    crate::data::fs::daemon_process::DaemonProcess::unified(data_paths.daemon());
                let _ = process.release_pidfile_owned_by(std::process::id());
                Err(error)
            }
        }
    }
    async fn build_claimed<F: ApiCommandFrontendFactory + 'static>(
        b: DaemonBootstrap<F>,
        built: Engines,
        config: EffectiveConfig,
        guard: DaemonGuard,
    ) -> Result<Arc<Self>, CommandError> {
        let settings = config.daemon();
        let core = Core::open(CoreDeps {
            env: b.env.clone(),
            data_paths: DataPaths::from_env(&b.env)?,
            daemon_paths: guard.paths().clone(),
            runtime: built.runtime.clone(),
            container_runtime: built.container_runtime.clone(),
            auth_engine: built.auth_engine.clone(),
            overlay_engine: built.overlay_engine.clone(),
            git_engine: built.git_engine.clone(),
            agent_engine: built.agent_engine.clone(),
            credential_monitor: built.credential_monitor.clone(),
            max_concurrent_jobs: settings.max_concurrent_jobs,
            terminal_hub: b.terminal_hub,
        })?;
        remove_retired_web_state(core.daemon_paths());
        let engines = Engines::from_core(&core, built.global_config.clone());
        let keys = ApiKeyStore::open(core.daemon_paths().api_keys_file())?;
        let tls =
            network::prepare_tls(&engines.auth_engine, core.daemon_paths(), &settings.network)?;
        let recovered = WorkerServices::from_core(
            WorkerConfig {
                port: settings
                    .network
                    .listeners
                    .get("default")
                    .filter(|l| l.enabled)
                    .map_or(9876, |l| l.listen.port()),
                bind_ip: std::net::Ipv4Addr::LOCALHOST.into(),
                workdirs: config
                    .worker_push_work_dirs()
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                workdir_roots: config
                    .worker_push_work_dir_roots()
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                env: b.env.clone(),
            },
            engines.clone(),
            &core,
        )
        .await?;
        let command_cancels = recovered.command_cancels.clone();
        let snapshots =
            Arc::new(crate::command::daemon_api::session_snapshots::SessionSnapshotWork::default());
        // Whichever features are on: a lease ends on time in any case.
        let leases = SessionLeases::new(LeaseParts {
            store: recovered.store.clone(),
            lifecycle_store: recovered.lifecycle_store.clone(),
            lifecycle: recovered.lifecycle().with_snapshots(snapshots.clone()),
            canceller: recovered.canceller(),
            setups: recovered.setup_cancels.clone(),
            engines: engines.clone(),
            paths: recovered.paths.clone(),
        })?;
        leases.restore()?;
        let api = Arc::new(crate::command::daemon_api::worker::WorkerApi {
            live_config: RwLock::new(Some(config.clone())),
            settings_tx: None,
            store: recovered.store.clone(),
            lifecycle_store: recovered.lifecycle_store.clone(),
            canceller: recovered.canceller(),
            setup_cancels: recovered.setup_cancels.clone(),
            paths: recovered.paths.clone(),
            workdirs: recovered.workdirs.clone(),
            workdir_roots: recovered.workdir_roots.clone(),
            started_at: core.started_at(),
            setup_stopping: std::sync::atomic::AtomicBool::new(false),
            snapshots,
            leases,
            task_handles: tokio::sync::Mutex::new(Vec::new()),
            engines: engines.clone(),
            sessions: recovered.sessions.clone(),
            event_buses: recovered.event_buses.clone(),
            setup_buses: tokio::sync::Mutex::new(HashMap::new()),
        });
        let event_buses = api.event_buses.clone();
        let worker = Arc::new(WorkerShared {
            api,
            command_cancels,
            recovery: recovered.recovery.clone(),
        });
        let worker_feature = WorkerFeature::new(
            worker.clone(),
            b.push_frontend_factory,
            settings.worker.clone(),
        );
        // As long as the daemon, whichever features are on.
        let cleanups = ContainerCleanups::new(CleanupParts {
            store: worker.store.clone(),
            lifecycle_store: worker.lifecycle_store.clone(),
            lifecycle: worker.lifecycle(),
            sessions: worker.sessions.clone(),
            runtime: engines.runtime.clone(),
            paths: worker.paths.clone(),
            cancels: worker.command_cancels.clone(),
            unfinished: worker_feature.clone(),
            profiles:
                crate::command::commands::launch_policy::profile_recovery::ProfileRecovery::new(
                    &engines,
                ),
            git: engines.git_engine.clone(),
        })?;
        let cleanup_task = cleanups.spawn(core.shutdown());
        crate::command::commands::launch_policy::profile_upkeep::ProfileUpkeep::new(
            &engines, &b.env,
        )?
        .spawn(core.shutdown());
        cleanups.wait_at_start().await;
        let engine_host =
            super::features::engine::engine_host(&core, b.engine_presentation.clone());
        let squad_feature = SquadFeature::new(
            &core,
            engines.clone(),
            engine_host.clone(),
            b.engine_presentation,
            super::features::worker::live_daemon_settings(worker.clone()),
            settings.squad.clone(),
        )?;
        let engine_feature = EngineFeature::new(settings.engine.clone(), engine_host.clone());
        let supervisors: BTreeMap<_, _> = [
            (
                FeatureName::Worker,
                FeatureSupervisor::new(worker_feature.clone(), core.clone()),
            ),
            (
                FeatureName::Squad,
                FeatureSupervisor::new(squad_feature.clone(), core.clone()),
            ),
            (
                FeatureName::Engine,
                FeatureSupervisor::new(engine_feature.clone(), core.clone()),
            ),
        ]
        .into();
        let pull = Some(worker_feature.pull_handle(&core)?);
        let runtime = Arc::new(Self {
            pull,
            grants: Mutex::new(PrerequisiteGrantStore::load(core.data_paths().home())),
            core,
            engines,
            config: RwLock::new(config.clone()),
            initial_config: config,
            supervisors,
            preparing: RwLock::new(BTreeMap::new()),
            squad: squad_feature.shared().clone(),
            worker,
            event_buses,
            keys,
            network: NetworkControl::new(ListenersDesired::new(&settings.network, tls, None)),
            listeners: RwLock::new(ListenerStatus::default()),
            guard,
            exit: tokio_util::sync::CancellationToken::new(),
            pid: std::process::id(),
            engine_host,
            engine_feature,
            squad_feature,
            apply_worker: Box::new(move |s| worker_feature.apply_settings(s)),
            changes: tokio::sync::Mutex::new(()),
            cleanup_task: Mutex::new(Some(cleanup_task)),
            shutdown_done: std::sync::atomic::AtomicBool::new(false),
            terminals: Default::default(),
        });
        // Before any feature starts a PTY: the lifecycle publisher subscribes here.
        runtime.terminals();
        for (f, enabled) in [
            (FeatureName::Worker, settings.worker.enabled),
            (FeatureName::Squad, settings.squad.enabled),
            (FeatureName::Engine, settings.engine.enabled),
        ] {
            if enabled {
                if let Err(error) = runtime.supervisors[&f]
                    .enable(EnabledBy::Config, None)
                    .await
                {
                    runtime
                        .shutdown(crate::data::daemon_state::StopMode::Now)
                        .await;
                    return Err(error.into());
                }
            }
        }
        Self::spawn_idle_watch(&runtime, std::time::Duration::from_secs(5));
        Ok(runtime)
    }
}

/// Delete what the removed web app left behind: browser credential material and
/// host paths that no one can revoke any more. Best effort; a file that cannot
/// be removed never stops the daemon.
fn remove_retired_web_state(paths: &crate::data::fs::daemon_paths::DaemonPaths) {
    for path in paths.retired_web_state_files() {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                "could not delete the removed web app's state file {}: {error}",
                path.display()
            ),
        }
    }
}
