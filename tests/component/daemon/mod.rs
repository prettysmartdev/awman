mod lifecycle;
mod resident;

mod api;
mod automation_routes;
mod git_results;
#[cfg(unix)]
mod host_access;
mod init_api;
mod read_only_status;
mod reload;
mod session_agents;
mod session_git_auth;
mod session_snapshots;
mod snapshot_release;
pub(crate) mod support;
// Local transport permissions are applicable on Unix; Windows owner-DACL
// coverage is a native-platform matrix obligation.
#[cfg(unix)]
mod local_security;

mod contexts;

mod cancel_cleanup;
mod kill_points;
pub(crate) mod lease_exec;
mod recovery_readiness;
mod restart_recovery;
mod session_leases;
mod workflow_context;

mod credential_updates;

mod ownership;
mod process_config;

mod store_unification;

mod session_lifecycle;

mod project;
