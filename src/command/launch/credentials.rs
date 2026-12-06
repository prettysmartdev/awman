//! The credentials step every agent launch shares (prepare stage 4):
//! resolve the agent's credentials off the executor.
//!
//! Only a workflow step may also refresh a near-expiry file-delivered
//! credential on the host first: that is `security.md` `HostAgentPinger`
//! trigger (c), the workflow pre-step guard ([`workflow_step_guard`]). Every
//! other launch (chat, `exec prompt`, authoring, audits, squad and dynamic
//! leaders) calls [`resolve`], which can never reach the host agent. The
//! refresh is bounded and advisory: a stale host credential never makes an
//! otherwise runnable step fail.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::project::ResolvedProjectWorkspace;
use crate::data::session::{AgentName, Session};
use crate::engine::agent::AgentEngine;
use crate::engine::auth::{AgentCredentials, CredentialDelivery};
use crate::engine::credential_refresh::RefreshOutcome;

/// A workflow step never waits longer than this for a host credential
/// refresh.
pub(crate) const CREDENTIAL_REFRESH_WAIT: Duration = Duration::from_secs(30);

/// A workflow step's resolved credentials, and the warning to show when the
/// refresh it needed did not happen.
pub(crate) struct StepCredentials {
    pub credentials: AgentCredentials,
    pub warning: Option<String>,
}

/// Resolve the agent's credentials on the blocking pool (keychain and
/// credential-file reads). Never refreshes on the host.
pub(crate) async fn resolve(
    engines: &Engines,
    launch_engine: &Arc<AgentEngine>,
    session: &Session,
    agent: &AgentName,
) -> Result<AgentCredentials, CommandError> {
    let (engines, launch_engine, session, agent) = (
        engines.clone(),
        launch_engine.clone(),
        session.clone(),
        agent.clone(),
    );
    super::off_executor(move || {
        Ok(launch_engine.resolve_launch_credentials(&engines.auth_engine, &session, &agent)?)
    })
    .await
}

/// The workflow pre-step guard (`security.md` trigger (c)): [`resolve`], and
/// when a file-delivered credential is within the refresh threshold of
/// expiry, refresh it on the host once (bounded by
/// [`CREDENTIAL_REFRESH_WAIT`]) and resolve again. The ping never resolves an
/// executable in the session's roots or the step's plan
/// ([`ping_excluded_roots`]). Only the workflow step factory calls this.
pub(crate) async fn workflow_step_guard(
    engines: &Engines,
    launch_engine: &Arc<AgentEngine>,
    session: &Session,
    plan: Option<&Arc<ResolvedProjectWorkspace>>,
    agent: &AgentName,
) -> Result<StepCredentials, CommandError> {
    let credentials = resolve(engines, launch_engine, session, agent).await?;
    let unrefreshed = |credentials| StepCredentials {
        credentials,
        warning: None,
    };
    let Some(monitor) = engines.credential_monitor.clone() else {
        return Ok(unrefreshed(credentials));
    };
    let refreshable = !engines.runtime.capabilities().kit_declarative
        && matches!(credentials.delivery, CredentialDelivery::File(_));
    let near_expiry = refreshable && {
        let (engines, session, agent) = (engines.clone(), session.clone(), agent.clone());
        super::off_executor(move || Ok(near_expiry(&engines, &session, &agent))).await?
    };
    if !near_expiry {
        return Ok(unrefreshed(credentials));
    }
    monitor.add_checkout_roots(ping_excluded_roots(session, plan.map(|p| &**p)));
    let outcome = monitor.refresh_now(agent, CREDENTIAL_REFRESH_WAIT).await;
    let warning = refresh_warning(&outcome);
    let credentials = if matches!(outcome, RefreshOutcome::Refreshed { .. }) {
        resolve(engines, launch_engine, session, agent).await?
    } else {
        credentials
    };
    Ok(StepCredentials {
        credentials,
        warning,
    })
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
