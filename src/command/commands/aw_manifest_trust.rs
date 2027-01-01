//! The sole command-side decision for aw inputs. No yes/yolo default,
//! preset, remote request or unattended retry can record an approval.
use super::agent_trust::{AgentTrustFrontend, TrustDecision};
use crate::command::{dispatch::Engines, error::CommandError};
use crate::data::{
    fs::agent_trust::AwManifestTrustStore,
    message::{MessageLevel, UserMessage, UserMessageSink},
    session::{AgentName, Session},
};
use crate::engine::{
    agent::{
        aw::{Refusal, Review},
        AgentEngine, AgentRunOptions,
    },
    error::EngineError,
};

pub fn review<F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    inspection: Review,
    session: &Session,
    run: &mut AgentRunOptions,
    frontend: &mut F,
) -> Result<(), CommandError> {
    review_with_access(inspection, session, run, frontend, !run.non_interactive)
}

fn review_with_access<F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    inspection: Review,
    session: &Session,
    run: &mut AgentRunOptions,
    frontend: &mut F,
    can_ask: bool,
) -> Result<(), CommandError> {
    for text in inspection.warnings(session, run) {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text,
        });
    }
    if let Some((store, key, hash)) = inspection.pending() {
        if !can_ask || run.non_interactive {
            return Err(EngineError::from(Refusal::Untrusted).into());
        }
        let prompt = crate::command::prompts::aw_manifest_confirm(inspection.body());
        if frontend.confirm_aw_manifest(&prompt)? != TrustDecision::Approve {
            return Err(EngineError::from(Refusal::Declined).into());
        }
        AwManifestTrustStore::approve(store, key, hash)?;
    }
    run.aw_manifest = Some(inspection.admit()?);
    Ok(())
}

/// A future on the heap. Every agent's launch passes these checks, so they
/// must not enlarge the shared launch futures, which are close to the default
/// thread stack in unoptimized builds.
pub(crate) type Boxed<F> = std::pin::Pin<Box<F>>;

/// Inspect the manifest without blocking the executor.
fn inspect(
    engine: &std::sync::Arc<AgentEngine>,
    session: &Session,
    agent: &AgentName,
    run: &AgentRunOptions,
) -> Boxed<impl std::future::Future<Output = Result<Review, CommandError>>> {
    let owned = Box::new((engine.clone(), session.clone(), agent.clone(), run.clone()));
    Box::pin(crate::command::launch::off_executor(move || {
        let (engine, session, agent, run) = &*owned;
        Ok(engine.inspect_aw(session, agent, run)?)
    }))
}

pub(crate) fn check<'a, F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    engine: &'a std::sync::Arc<AgentEngine>,
    session: &'a Session,
    agent: &'a AgentName,
    run: &'a mut AgentRunOptions,
    frontend: &'a mut F,
) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
    let can_ask = !run.non_interactive;
    check_with_access(engine, session, agent, run, frontend, can_ask)
}

/// Inspect and review one launch of `agent`; a no-op for an agent without a
/// manifest. Workflows decide `can_ask` from their frontend.
pub(crate) fn check_with_access<'a, F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    engine: &'a std::sync::Arc<AgentEngine>,
    session: &'a Session,
    agent: &'a AgentName,
    run: &'a mut AgentRunOptions,
    frontend: &'a mut F,
    can_ask: bool,
) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
    Box::pin(async move {
        if agent.as_str() != "aw" {
            return Ok(());
        }
        let inspection = inspect(engine, session, agent, run).await?;
        review_with_access(inspection, session, run, frontend, can_ask)
    })
}

/// Review again when the prepared image turned out to have another guest home
/// than the one assumed before it existed; a no-op otherwise.
pub(crate) fn recheck_home<'a, F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    engine: &'a std::sync::Arc<AgentEngine>,
    session: &'a Session,
    agent: &'a AgentName,
    run: &'a mut AgentRunOptions,
    frontend: &'a mut F,
) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
    Box::pin(async move {
        if run.aw_manifest.is_none() {
            return Ok(());
        }
        let (e, s, a, r) = (engine.clone(), session.clone(), agent.clone(), run.clone());
        if crate::command::launch::off_executor(move || Ok(e.aw_home_changed(&s, &a, &r))).await? {
            check(engine, session, agent, run, frontend).await?;
        }
        Ok(())
    })
}

/// Base selection used when no entry-specific overlays exist (ready and
/// lease provisioning). The same resolver and policy run again at launch.
pub(crate) fn base(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
) -> Result<AgentRunOptions, CommandError> {
    use crate::command::project::launch_plan::{resolve_launch_plan, LaunchPlanRequest};
    let collected = session.collected_overlays(vec![], None, None)?;
    let workspace_plan = resolve_launch_plan(
        session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        LaunchPlanRequest {
            access: crate::data::workspace::WorkspaceAccess::ReadWrite,
            agent: Some(agent),
            other_guest_paths: super::launch_policy::overlay_guest_paths(session, &collected)?,
            checkouts: &[],
        },
    )?;
    let mut run = AgentRunOptions {
        workspace_plan,
        command_secrets: engines.command_secrets(),
        ..Default::default()
    };
    super::launch_policy::apply_collected_overlays(collected, &mut run);
    Ok(run)
}

pub(crate) fn unattended(
    engine: &AgentEngine,
    session: &Session,
    agent: &AgentName,
    run: &mut AgentRunOptions,
) -> Result<(), EngineError> {
    if agent.as_str() == "aw" {
        run.aw_manifest = Some(engine.inspect_aw(session, agent, run)?.admit()?);
    }
    Ok(())
}
