//! The credentials step every agent launch shares (prepare stage 4):
//! resolve the agent's credentials off the executor.
//!
//! Only a workflow step may also refresh a near-expiry file-delivered
//! credential on the host first: that is `security.md` `HostAgentPinger`
//! trigger (c), the workflow pre-step guard ([`workflow_step_guard`]). Every
//! other launch (chat, `exec prompt`, authoring, audits, squad and dynamic
//! leaders) calls [`resolve`], which can never reach the host agent. The
//! refresh is bounded. The workflow start gate verifies the actual file
//! after staging, so a failed rotation can still use a valid credential.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::project::ResolvedProjectWorkspace;
use crate::data::session::{AgentName, Session};
use crate::engine::agent::{AgentEngine, AgentRunOptions};
use crate::engine::auth::credential::{CredentialFingerprint, HostCredentialSource};
use crate::engine::auth::keychain::refreshable_spec_for;
use crate::engine::auth::{AgentCredentials, CredentialDelivery};
use crate::engine::credential_refresh::RefreshOutcome;
use crate::engine::error::EngineError;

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
    definition: &crate::engine::agent::ResolvedAgent,
) -> Result<AgentCredentials, CommandError> {
    let definition = definition.clone();
    let (engines, launch_engine, session, agent) = (
        engines.clone(),
        launch_engine.clone(),
        session.clone(),
        agent.clone(),
    );
    super::off_executor(move || {
        Ok(launch_engine.resolve_launch_credentials_for(
            &engines.auth_engine,
            &session,
            &agent,
            &definition,
        )?)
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
    definition: &crate::engine::agent::ResolvedAgent,
    options: &AgentRunOptions,
) -> Result<StepCredentials, CommandError> {
    let credentials = resolve(engines, launch_engine, session, agent, definition).await?;
    let unrefreshed = |credentials| StepCredentials {
        credentials,
        warning: None,
    };
    let Some(monitor) = engines.credential_monitor.clone() else {
        return Ok(unrefreshed(credentials));
    };
    let refreshable = matches!(credentials.delivery, CredentialDelivery::File(_))
        && !provider_env(session, agent, options);
    let near_expiry = refreshable && {
        let (source, agent) = (monitor.clone(), agent.clone());
        let threshold = session.effective_config().auth_refresh().threshold;
        super::off_executor(move || {
            Ok(source
                .credential_state(&agent)
                .is_ok_and(|(_, expiry)| expiry.is_some_and(|time| near_expiry(time, threshold))))
        })
        .await?
    };
    if !near_expiry {
        return Ok(unrefreshed(credentials));
    }
    monitor.add_checkout_roots(ping_excluded_roots(session, plan.map(|p| &**p)));
    let outcome = monitor.refresh_now(agent, CREDENTIAL_REFRESH_WAIT).await;
    let warning = refresh_warning(&outcome);
    let credentials = if matches!(outcome, RefreshOutcome::Refreshed { .. }) {
        resolve(engines, launch_engine, session, agent, definition).await?
    } else {
        credentials
    };
    Ok(StepCredentials {
        credentials,
        warning,
    })
}

/// Match the provider-level override used by container option resolution.
/// A declared but unset variable does not displace the managed file.
pub(crate) fn provider_env(
    session: &Session,
    agent: &AgentName,
    options: &AgentRunOptions,
) -> bool {
    use crate::engine::auth::service_for_credential;
    let Some(service) = refreshable_spec_for(agent)
        .and_then(|spec| service_for_credential(spec.credential_env_key))
    else {
        return false;
    };
    options.env_passthrough.iter().flatten().any(|key| {
        service_for_credential(key) == Some(service)
            && (options
                .command_secrets
                .as_ref()
                .and_then(|s| s.get(key))
                .is_some_and(|v| !v.expose().is_empty())
                || session
                    .env()
                    .host_payload(key)
                    .is_some_and(|v| !v.is_empty()))
    })
}

pub(crate) fn auth_error(agent: &AgentName, reason: &str) -> EngineError {
    EngineError::Auth(format!(
        "{agent} authentication failed: {reason}. Check the host login and run `awman ready --agent {agent}`"
    ))
}

/// Read the actual staged file, including any rewrite made by the live
/// monitor. A successful ping alone says nothing about delivery.
async fn staged_status(
    delivery: &crate::engine::auth::RefreshableCredentialDelivery,
) -> Result<(CredentialFingerprint, Option<SystemTime>), EngineError> {
    let agent = delivery.agent.clone();
    let source = HostCredentialSource::HostFile {
        path: delivery.staged_path.clone(),
    };
    tokio::task::spawn_blocking(move || {
        let spec = refreshable_spec_for(&agent)
            .ok_or_else(|| auth_error(&agent, "unknown credential source"))?;
        let snapshot =
            (spec.read)(&source).map_err(|_| auth_error(&agent, "staged credential unreadable"))?;
        Ok((
            CredentialFingerprint::of(&snapshot),
            (spec.expiry)(&snapshot),
        ))
    })
    .await
    .map_err(|e| EngineError::Other(format!("checking staged credential failed: {e}")))?
}

pub(super) async fn check_staged(
    monitor: &crate::engine::credential_refresh::CredentialRefreshMonitor,
    delivery: &crate::engine::auth::RefreshableCredentialDelivery,
    leader: bool,
    threshold: Duration,
    frontend: &mut dyn super::LaunchReports,
) -> Result<CredentialFingerprint, EngineError> {
    let mut status = staged_status(delivery).await?;
    let near = |expiry| near_expiry(expiry, threshold);
    if leader && status.1.is_some_and(near) {
        monitor
            .wait_for_first_tick(&delivery.staged_path, CREDENTIAL_REFRESH_WAIT)
            .await;
        status = staged_status(delivery).await?;
        if status
            .1
            .is_some_and(|time| time > SystemTime::now() && near(time))
        {
            frontend.write_message(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Warning,
                text: format!(
                    "{} leader credential is still near expiry after the live refresh check",
                    delivery.agent
                ),
            });
        }
    }
    if status.1.is_some_and(|expiry| expiry <= SystemTime::now()) {
        return Err(auth_error(
            &delivery.agent,
            "credential still expired after refresh",
        ));
    }
    Ok(status.0)
}

fn near_expiry(expiry: SystemTime, threshold: Duration) -> bool {
    expiry.duration_since(SystemTime::now()).unwrap_or_default() < threshold
}

/// Roots the host-agent credential ping must never resolve an executable
/// in: the one set `ready` uses too.
pub(crate) use crate::engine::ready::host_agent::ping_excluded_roots;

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
