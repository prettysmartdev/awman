//! The daemon process host: bootstraps the unified runtime with this layer's
//! presentation adapters and serves its listeners until shutdown.
//!
//! Both listeners serve the same route tree; the network host follows live policy.
mod network;
use crate::command::daemon_api::DaemonApi;
use crate::command::daemon_runtime::{DaemonBootstrap, DaemonRuntime, LocalTransport};
use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::daemon_state::StopMode;
use crate::data::fs::daemon_sidecar::{ServerSidecar, SidecarTransportKind};
use crate::engine::daemon::core::{TerminalHub, TerminalHubConfig};
use crate::engine::daemon::DaemonClaim;
use crate::frontend::api::{local, routes};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How the hosting frontend stops a foreground daemon: the CLI's two-stage
/// Ctrl-C. `drain` stops it gracefully (`StopMode::Drain`); `force`, while a
/// drain runs, cancels jobs at once (`StopMode::Now`). The daemon finishes
/// either stop itself (leases released, listeners and sidecar removed)
/// before it returns. SIGTERM from a service manager is read here as well.
#[derive(Clone, Default)]
pub struct DaemonStop {
    pub drain: CancellationToken,
    pub force: CancellationToken,
}

/// Bootstrap the daemon for `env` and serve it until `stop`, a SIGTERM, a
/// `daemon stop`, or the last ephemeral feature idling out.
pub async fn run(
    env: EnvSnapshot,
    set: crate::data::config::overrides::ConfigOverrides,
    stop: DaemonStop,
) -> Result<(), CommandError> {
    let (runtime, claim) = DaemonRuntime::bootstrap(DaemonBootstrap {
        env,
        set,
        push_frontend_factory: crate::frontend::api::ApiFrontendFactory,
        terminal_hub: Arc::new(TerminalHub::new(TerminalHubConfig::default())),
        engine_presentation: Arc::new(crate::frontend::tui::command_frontend::TuiPresentation),
    })
    .await?;
    serve(runtime, claim, stop).await
}

/// Serve a bootstrapped runtime. `claim` owns the daemon root until every
/// listener is gone, so a successor can neither open the database nor bind the
/// endpoint before that. As a parameter it also outlives them on each error.
pub async fn serve(
    runtime: Arc<DaemonRuntime>,
    claim: DaemonClaim,
    stop: DaemonStop,
) -> Result<(), CommandError> {
    // Install the handler before publishing an endpoint. Another runtime
    // thread can serve status immediately after bind, before this task next
    // polls.
    let mut terminate = match TerminateSignal::new() {
        Ok(signals) => signals,
        Err(error) => {
            runtime.shutdown(StopMode::Now).await;
            return Err(error);
        }
    };
    let api = Arc::new(DaemonApi::new(runtime.clone()));
    let paths = runtime.daemon_paths().clone();
    let bound = local::start_claimed(
        &claim,
        &paths.local_endpoint(),
        routes::build_router_for_listener(api.clone(), routes::ListenerPolicy::Local),
    );
    let (listener, bind) = match bound {
        Ok(bound) => bound,
        Err(error) => {
            runtime.shutdown(StopMode::Now).await;
            return Err(error);
        }
    };
    runtime.set_local_listener(
        match bind.transport {
            SidecarTransportKind::UnixSocket => LocalTransport::UnixSocket,
            SidecarTransportKind::NamedPipe => LocalTransport::NamedPipe,
        },
        bind.address.clone(),
    );
    let network = network::NetworkListener::start(runtime.clone(), api);
    let mut sidecar = ServerSidecar::current(claim.pid(), bind.sidecar_transport());
    sidecar.started_at = runtime.started_at;
    if let Err(error) = sidecar.write(&paths.server_meta_file()) {
        drop(listener);
        runtime.shutdown(StopMode::Now).await;
        return Err(error.into());
    }
    tracing::info!(address = %bind.address, "awman daemon listening");

    let exit = runtime.exit_signal();
    tokio::select! {
        _ = exit.cancelled() => tracing::info!("awman daemon exit requested"),
        _ = stop.drain.cancelled() => tracing::info!("awman daemon stopping on interrupt"),
        _ = terminate.wait() => tracing::info!("awman daemon stopping on signal"),
    }
    let rt = &*runtime;
    stop_runtime(|mode| rt.shutdown(mode), &stop.force, terminate.wait()).await;
    drop(network);
    listener.shutdown().await;
    drop(listener);
    claim.finish();
    tracing::info!("awman daemon stopped");
    Ok(())
}

/// Drain through `shutdown`; a forced stop (`force`, or `terminate`
/// completing) while it drains switches to `StopMode::Now`, which this still
/// waits for.
async fn stop_runtime<F, Fut>(
    shutdown: F,
    force: &CancellationToken,
    terminate: impl std::future::Future<Output = ()>,
) where
    F: Fn(StopMode) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    tokio::select! {
        _ = shutdown(StopMode::Drain) => {},
        _ = force.cancelled() => shutdown(StopMode::Now).await,
        _ = terminate => shutdown(StopMode::Now).await,
    }
}

/// SIGTERM (Ctrl-Break on Windows): a service manager stopping the daemon.
/// Ctrl-C is the hosting frontend's, which hands it over as [`DaemonStop`].
struct TerminateSignal {
    #[cfg(unix)]
    inner: tokio::signal::unix::Signal,
    #[cfg(windows)]
    inner: tokio::signal::windows::CtrlBreak,
}
impl TerminateSignal {
    fn new() -> Result<Self, CommandError> {
        let error =
            |e| CommandError::Other(format!("cannot install daemon shutdown handlers: {e}"));
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                inner: signal(SignalKind::terminate()).map_err(error)?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                inner: tokio::signal::windows::ctrl_break().map_err(error)?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = error;
            Ok(Self {})
        }
    }
    async fn wait(&mut self) {
        #[cfg(any(unix, windows))]
        self.inner.recv().await;
        #[cfg(not(any(unix, windows)))]
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Record each stop; a drain never finishes on its own.
    fn recorder(
        modes: &Mutex<Vec<StopMode>>,
    ) -> impl Fn(StopMode) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + '_
    {
        move |mode| {
            modes.lock().unwrap().push(mode);
            Box::pin(async move {
                if mode == StopMode::Drain {
                    std::future::pending::<()>().await;
                }
            })
        }
    }

    #[tokio::test]
    async fn the_second_stage_forces_a_drain_and_waits_for_the_forced_stop() {
        let modes = Mutex::new(Vec::new());
        let force = CancellationToken::new();
        let pressed = force.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            pressed.cancel();
        });
        stop_runtime(recorder(&modes), &force, std::future::pending()).await;
        assert_eq!(*modes.lock().unwrap(), vec![StopMode::Drain, StopMode::Now]);
    }

    #[tokio::test]
    async fn sigterm_while_draining_forces_too() {
        let modes = Mutex::new(Vec::new());
        stop_runtime(
            recorder(&modes),
            &CancellationToken::new(),
            std::future::ready(()),
        )
        .await;
        assert_eq!(*modes.lock().unwrap(), vec![StopMode::Drain, StopMode::Now]);
    }

    #[tokio::test]
    async fn a_drain_that_finishes_is_the_whole_stop() {
        let modes = Mutex::new(Vec::new());
        let record = |mode| {
            modes.lock().unwrap().push(mode);
            std::future::ready(())
        };
        stop_runtime(record, &CancellationToken::new(), std::future::pending()).await;
        assert_eq!(*modes.lock().unwrap(), vec![StopMode::Drain]);
    }
}
