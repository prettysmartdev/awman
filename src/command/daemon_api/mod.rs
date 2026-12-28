//! Resource operations shared by the daemon transports and clients.
pub mod capabilities;
pub mod command_context;
pub mod contexts;
pub mod core;
// WI 0142: typed `/v1/engine/*` operations (filled by engine-api-routes).
pub mod engine;
pub mod host_access;
pub mod keys;
pub mod operations;
// WI 0045: `/v1/projects` typed operations.
pub mod projects;
pub mod squad;
pub mod terminals;
pub mod worker;
// WI 0143: `/v1/worker/{servers,queue,leases}` over the Layer 2 pull worker.
pub mod session_snapshots;
pub mod snapshot_start;
pub mod worker_pull;
pub mod worker_snapshots;
pub mod workflow_view;
use crate::command::commands::squad::gateway::TaskGateway;
use crate::command::daemon_runtime::DaemonRuntime;
use crate::command::dispatch::Engines;
pub use operations::{Feature, FeatureState, Operation};
use std::sync::{Arc, Mutex};

pub struct DaemonApi {
    pub(crate) squad_mutation: tokio::sync::Mutex<()>,
    pub runtime: Arc<DaemonRuntime>,
    pub worker: Option<Arc<worker::WorkerApi>>,
    pub squad: Option<Arc<dyn TaskGateway>>,
    pub engines: Engines,
    /// `/v1/terminals` (WI 0141): the daemon's one set of terminal operations,
    /// shared by both listeners so the input grant is daemon-wide.
    pub terminals: Arc<crate::command::terminals::TerminalOperations>,
    /// The pull worker (WI 0143), when this daemon runs one. Without it the
    /// pull routes answer from config and the lease store and refuse
    /// queue/claim/release with `503 pull_disabled`.
    pub pull: Option<Arc<dyn worker_pull::PullHandle>>,
    /// The address `GET /v1/status` reports to the local owner.
    pub host_access: host_access::HostAccessProbe,
}
impl DaemonApi {
    pub fn new(runtime: Arc<DaemonRuntime>) -> Self {
        Self {
            squad_mutation: Default::default(),
            worker: Some(runtime.worker().api.clone()),
            squad: Some(runtime.squad().gateway.clone()),
            engines: runtime.engines().clone(),
            terminals: runtime.terminals(),
            pull: runtime.pull_handle(),
            host_access: Default::default(),
            runtime,
        }
    }

    pub fn grant_store(
        &self,
    ) -> &Mutex<crate::data::fs::prerequisite_grants::PrerequisiteGrantStore> {
        self.runtime.grants()
    }
}
