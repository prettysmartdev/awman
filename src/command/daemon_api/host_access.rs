//! `host_access` in `GET /v1/status`: how a service on this machine is
//! reached from an agent, for the local owner only.
//!
//! It is reported when an agent can really use it: `network.hostPorts` lists
//! a port and the runtime names an address of this machine. In every other
//! case, a failed or slow runtime included, it is left out.

use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::data::config::host_access::HOST_NAME;
use crate::data::config::EffectiveConfig;
use crate::engine::agent_runtime::AgentRuntimeEngine;

/// Advertised together with [`HostAccess`], never alone.
pub const HOST_ACCESS_CAPABILITY: &str = "host_access";

/// How long an answer is used again. A runtime restart can move the address,
/// so this stays at a few seconds.
const DEFAULT_WINDOW: Duration = Duration::from_secs(3);

/// The most time one status request spends on the runtime. `/v1/status` is
/// also the readiness probe, whose clients wait five seconds.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAccess {
    /// The name an agent dials.
    pub name: String,
    /// The address of this machine on which a service must listen.
    pub address: IpAddr,
}

/// Asks the runtime for the address, at most once per window.
pub struct HostAccessProbe {
    window: Mutex<Duration>,
    last: tokio::sync::Mutex<Option<(Instant, Option<IpAddr>)>>,
}

impl Default for HostAccessProbe {
    fn default() -> Self {
        Self {
            window: Mutex::new(DEFAULT_WINDOW),
            last: Default::default(),
        }
    }
}

impl HostAccessProbe {
    /// Change how long an answer is used again; zero asks every time.
    pub fn set_window(&self, window: Duration) {
        *self.window.lock().unwrap_or_else(|e| e.into_inner()) = window;
    }

    /// The current state for `config`, or `None` when it is not available.
    pub async fn current(
        &self,
        config: &EffectiveConfig,
        runtime: &Arc<dyn AgentRuntimeEngine>,
    ) -> Option<HostAccess> {
        // Builtin adds its network mode to the list and enforces both.
        let ports = if runtime.capabilities().per_launch_vm_settings {
            config.builtin_network().map(|network| network.host_ports)
        } else {
            config.host_ports()
        };
        if ports.is_ok_and(|ports| !ports.is_empty()) {
            // On a timeout the state stays empty, so no old answer survives.
            let address = tokio::time::timeout(PROBE_TIMEOUT, self.address(runtime))
                .await
                .ok()
                .flatten()?;
            return Some(HostAccess {
                name: HOST_NAME.into(),
                address,
            });
        }
        None
    }

    async fn address(&self, runtime: &Arc<dyn AgentRuntimeEngine>) -> Option<IpAddr> {
        let window = *self.window.lock().unwrap_or_else(|e| e.into_inner());
        let mut last = self.last.lock().await;
        if let Some((at, address)) = *last {
            if at.elapsed() < window {
                return address;
            }
        }
        *last = None;
        let runtime = runtime.clone();
        let asked = Instant::now();
        let address = tokio::task::spawn_blocking(move || runtime.host_access_address())
            .await
            .ok()
            .and_then(|answer| {
                answer
                    .inspect_err(|error| tracing::debug!(%error, "no host access address"))
                    .ok()
            })
            .flatten()
            .filter(|address| !address.is_unspecified());
        *last = Some((asked, address));
        address
    }
}
