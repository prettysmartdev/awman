//! API HTTP frontend — router, listener, signal handling, and serving only.

pub mod browser;
pub mod command_frontend;
mod command_secrets;
mod git_auth;
// WI 0142: `/v1/engine/*` HTTP adapter and the `awman.frontend.v1` WebSocket (filled by engine-api-routes).
mod command_context;
mod contexts;
pub mod engine;
pub mod error;
pub mod frontend_socket;
pub mod local;
pub mod outputs;
pub mod projects;
// WI 0118: target-issued admission.
mod project_admissions;
pub mod routes;
pub mod terminals;
pub mod workflow_view;
// WI 0143: `/v1/worker/{servers,queue,leases}` bindings.
pub mod worker_pull;
pub use routes::BrowserRequest;

use crate::command::commands::api_server::queue_worker::ApiCommandFrontendFactory;
use crate::data::fs::api_command_log::CommandStateWriter;

/// Layer 3 construction of the concrete API presentation adapter.
#[derive(Clone, Copy, Default)]
pub struct ApiFrontendFactory;

impl ApiCommandFrontendFactory for ApiFrontendFactory {
    type Frontend = command_frontend::ApiDispatchFrontend;

    fn frontend_for(
        &self,
        command: &crate::data::fs::api_db::CommandRecord,
        event_bus: crate::command::commands::api_server::event_bus::EventBusSender,
        state_writer: CommandStateWriter,
        interaction: crate::command::interaction::InteractionDecision,
        shared_store: &std::sync::Arc<crate::data::fs::api_db::SqliteSessionStore>,
    ) -> Self::Frontend {
        let args: Vec<String> = serde_json::from_str(&command.args).unwrap_or_default();
        command_frontend::ApiDispatchFrontend::for_frontend(
            &command.subcommand,
            &args,
            event_bus,
            crate::command::dispatch::catalogue::FrontendKind::Daemon {
                feature: crate::data::daemon_state::FeatureName::Worker,
                listener: if command.listener == "network" {
                    crate::data::daemon_state::CommandListener::Network
                } else {
                    crate::data::daemon_state::CommandListener::Local
                },
            },
        )
        .with_interaction(interaction)
        .with_state_writer(state_writer)
        .with_shared_store(std::sync::Arc::clone(shared_store))
        .deferring_done()
    }
}
