//! The credentials step every agent launch shares (prepare stage 4):
//! resolve the agent's credentials, and when a file-delivered credential is
//! on the edge of expiry, refresh it on the host first and resolve again.
//! The refresh is bounded and advisory: a stale host credential never makes
//! an otherwise runnable launch fail.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::command::dispatch::Engines;
use crate::data::project::ResolvedProjectWorkspace;
use crate::data::session::{AgentName, Session};
use crate::engine::agent::AgentEngine;
use crate::engine::auth::{AgentCredentials, CredentialDelivery};
use crate::engine::credential_refresh::{CredentialRefreshMonitor, RefreshOutcome};
use crate::engine::error::EngineError;

/// A launch never waits longer than this for a host credential refresh.
pub(crate) const CREDENTIAL_REFRESH_WAIT: Duration = Duration::from_secs(30);

/// Resolved credentials, and the warning to show when a refresh it needed
/// did not happen.
pub(crate) struct LaunchCredentials {
    pub credentials: AgentCredentials,
    pub warning: Option<String>,
}

/// Blocking: may wait up to [`CREDENTIAL_REFRESH_WAIT`] for a host refresh.
/// Async callers run it on the blocking pool.
pub(crate) fn launch_credentials(
    engines: &Engines,
    launch_engine: &AgentEngine,
    session: &Session,
    plan: Option<&ResolvedProjectWorkspace>,
    agent: &AgentName,
) -> Result<LaunchCredentials, EngineError> {
    let credentials =
        launch_engine.resolve_launch_credentials(&engines.auth_engine, session, agent)?;
    let file_delivered = !engines.runtime.capabilities().kit_declarative
        && matches!(credentials.delivery, CredentialDelivery::File(_));
    // Only a launch that can refresh reads the host credential's expiry.
    let Some(monitor) = engines
        .credential_monitor
        .clone()
        .filter(|_| file_delivered && near_expiry(engines, session, agent))
    else {
        return Ok(LaunchCredentials {
            credentials,
            warning: None,
        });
    };
    let outcome = refresh_blocking(monitor, agent.clone(), ping_excluded_roots(session, plan));
    let warning = refresh_warning(&outcome);
    let credentials = if matches!(outcome, RefreshOutcome::Refreshed { .. }) {
        launch_engine.resolve_launch_credentials(&engines.auth_engine, session, agent)?
    } else {
        credentials
    };
    Ok(LaunchCredentials {
        credentials,
        warning,
    })
}

/// [`launch_credentials`] on the blocking pool, for async callers.
pub(crate) async fn launch_credentials_async(
    engines: &Engines,
    launch_engine: &Arc<AgentEngine>,
    session: &Session,
    plan: Option<&Arc<ResolvedProjectWorkspace>>,
    agent: &AgentName,
) -> Result<LaunchCredentials, crate::command::error::CommandError> {
    let (engines, launch_engine, session, plan, agent) = (
        engines.clone(),
        launch_engine.clone(),
        session.clone(),
        plan.cloned(),
        agent.clone(),
    );
    tokio::task::spawn_blocking(move || {
        launch_credentials(&engines, &launch_engine, &session, plan.as_deref(), &agent)
    })
    .await
    .map_err(|e| {
        crate::command::error::CommandError::Other(format!("resolving credentials failed: {e}"))
    })?
    .map_err(Into::into)
}

fn near_expiry(engines: &Engines, session: &Session, agent: &AgentName) -> bool {
    let threshold = session.effective_config().auth_refresh().threshold;
    engines
        .auth_engine
        .list_agent_credentials(agent)
        .ok()
        .and_then(|status| status.expires_at)
        .is_some_and(
            |expires_at| match expires_at.duration_since(std::time::SystemTime::now()) {
                Ok(remaining) => remaining < threshold,
                Err(_) => true,
            },
        )
}

/// Roots the host-agent credential ping must never resolve an executable
/// in: the session's working directory, Git root and definition root, and in
/// a named project every pinned binding root and every checkout and Git
/// directory the plan mounts (security review M2).
pub(crate) fn ping_excluded_roots(
    session: &Session,
    plan: Option<&ResolvedProjectWorkspace>,
) -> Vec<PathBuf> {
    let mut roots = vec![
        session.working_dir().to_path_buf(),
        session.git_root().to_path_buf(),
        session.definition_root().to_path_buf(),
    ];
    if let Some(pin) = session.project() {
        roots.extend(pin.host_roots());
    }
    if let Some(plan) = plan {
        roots.extend(plan.host_roots());
    }
    roots
}

/// Drive one bounded refresh on a short-lived current-thread runtime, so
/// synchronous callers (the workflow step factory) need no runtime of their
/// own.
pub(crate) fn refresh_blocking(
    monitor: Arc<CredentialRefreshMonitor>,
    agent: AgentName,
    checkout_roots: Vec<PathBuf>,
) -> RefreshOutcome {
    monitor.add_checkout_roots(checkout_roots);
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("credential refresh worker could not start: {e}"))?;
                Ok(runtime.block_on(monitor.refresh_now(&agent, CREDENTIAL_REFRESH_WAIT)))
            })
            .join()
            .unwrap_or_else(|_| Err("credential refresh worker stopped unexpectedly".to_string()))
            .unwrap_or_else(|remediation| RefreshOutcome::Stale { remediation })
    })
}

pub(crate) fn refresh_warning(outcome: &RefreshOutcome) -> Option<String> {
    match outcome {
        RefreshOutcome::Stale { remediation } => {
            Some(format!("credential refresh did not advance; {remediation}"))
        }
        RefreshOutcome::Unavailable { reason } => {
            Some(format!("credential refresh unavailable: {reason}"))
        }
        RefreshOutcome::NotNeeded { .. } | RefreshOutcome::Refreshed { .. } => None,
    }
}
