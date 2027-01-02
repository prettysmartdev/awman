//! The sole command-side decision for aw inputs. No yes/yolo default,
//! preset, remote request or unattended retry can record an approval.
use super::agent_trust::{AgentTrustFrontend, TrustDecision};
use super::session_worktree::{anchor_relative_overlays, PreparedSession, SessionCheckoutPlan};
use super::workflow_prerequisites::NamingReviewFrontend;
use crate::command::{dispatch::Engines, error::CommandError};
use crate::data::{
    aw_manifest::changes,
    config::overlays::TypedOverlay,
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
use std::collections::BTreeSet;

/// The first review of a launch: show its warnings, then decide.
pub fn review<F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    inspection: Review,
    session: &Session,
    run: &mut AgentRunOptions,
    frontend: &mut F,
) -> Result<(), CommandError> {
    warn(&inspection, session, run, frontend, &mut BTreeSet::new());
    review_with_access(inspection, run, frontend, !run.non_interactive)
}

/// Show each warning that is not in `shown` yet, on every route.
fn warn<F: UserMessageSink + ?Sized>(
    inspection: &Review,
    session: &Session,
    run: &AgentRunOptions,
    frontend: &mut F,
    shown: &mut BTreeSet<String>,
) {
    for text in inspection.warnings(session, run) {
        if shown.insert(text.clone()) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            });
        }
    }
}

/// Decide without the warnings.
fn review_with_access<F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    inspection: Review,
    run: &mut AgentRunOptions,
    frontend: &mut F,
    can_ask: bool,
) -> Result<(), CommandError> {
    if let Some((store, key, hash)) = inspection.pending() {
        if !can_ask || run.non_interactive {
            return Err(EngineError::from(inspection.untrusted()).into());
        }
        let body = inspection.body();
        let changed = AwManifestTrustStore::reviewed(store, key)
            .and_then(|before| changes(&before, body))
            .map(|lines| {
                let manifest = body.lines().next().unwrap_or_default();
                format!("{manifest}\nChanged since your last approval (- before, + now):\n{lines}")
            });
        let prompt =
            crate::command::prompts::aw_manifest_confirm(changed.as_deref().unwrap_or(body));
        let answer = frontend.confirm_aw_manifest(&prompt);
        // A frontend with nobody to ask does not know which manifest it was.
        if let Err(CommandError::Engine(EngineError::AwManifest(Refusal::Untrusted(_)))) = answer {
            return Err(EngineError::from(inspection.untrusted()).into());
        }
        if answer? != TrustDecision::Approve {
            return Err(EngineError::from(Refusal::Declined).into());
        }
        AwManifestTrustStore::approve(store, key, hash, body)?;
    }
    run.aw_manifest = Some(inspection.admit()?);
    Ok(())
}

/// After a launch ended, on every route: keep the forks aw made in it for
/// the worktree and say how to run each, in the worktree the launch chose.
pub(crate) fn keep_forks<F: UserMessageSink + ?Sized>(
    admitted: Option<&crate::engine::agent::aw::AdmittedAwManifest>,
    worktree: Option<&std::path::Path>,
    frontend: &mut F,
) {
    let launch = super::session_worktree::worktree_flag(worktree);
    for text in admitted.into_iter().flat_map(|m| m.keep_forks(&launch)) {
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text,
        });
    }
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

/// Inspect and review one launch; a no-op for an agent without a manifest.
pub(crate) fn check<'a, F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    engine: &'a std::sync::Arc<AgentEngine>,
    session: &'a Session,
    agent: &'a AgentName,
    run: &'a mut AgentRunOptions,
    frontend: &'a mut F,
) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
    Box::pin(async move {
        check_once(engine, session, agent, run, frontend, &mut BTreeSet::new()).await
    })
}

/// [`check`] for one launch of several: a warning in `shown` is not repeated.
pub(crate) fn check_once<'a, F: AgentTrustFrontend + UserMessageSink + ?Sized>(
    engine: &'a std::sync::Arc<AgentEngine>,
    session: &'a Session,
    agent: &'a AgentName,
    run: &'a mut AgentRunOptions,
    frontend: &'a mut F,
    shown: &'a mut BTreeSet<String>,
) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
    Box::pin(async move {
        if agent.as_str() != "aw" {
            return Ok(());
        }
        let inspection = inspect(engine, session, agent, run).await?;
        warn(&inspection, session, run, frontend, shown);
        review_with_access(inspection, run, frontend, !run.non_interactive)
    })
}

/// [`check`] for a workflow's leader or step, which decides `can_ask` from its
/// frontend. The run's own check has shown the warnings.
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
        review_with_access(inspection, run, frontend, can_ask)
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
            let inspection = inspect(engine, session, agent, run).await?;
            review_with_access(inspection, run, frontend, !run.non_interactive)?;
        }
        Ok(())
    })
}

/// Base selection used when no entry-specific overlays exist (lease
/// provisioning and queued jobs). The same resolver and policy run again at
/// launch.
pub(crate) fn base(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
) -> Result<AgentRunOptions, CommandError> {
    selected(engines, session, agent, vec![], &[])
}

fn selected(
    engines: &Engines,
    session: &Session,
    agent: &AgentName,
    overlays: Vec<TypedOverlay>,
    checkouts: &[crate::data::project::RepoCheckout],
) -> Result<AgentRunOptions, CommandError> {
    use crate::command::project::launch_plan::{resolve_launch_plan, LaunchPlanRequest};
    let collected = session.collected_overlays(overlays, None, None)?;
    let workspace_plan = resolve_launch_plan(
        session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        LaunchPlanRequest {
            access: crate::data::workspace::WorkspaceAccess::ReadWrite,
            agent: Some(agent),
            other_guest_paths: super::launch_policy::overlay_guest_paths(session, &collected)?,
            checkouts,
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

/// Worktree preparation through `ready`'s frontend. New names are not asked
/// about: the launch that follows reuses the worktree.
struct Unnamed<'a>(&'a mut dyn super::ready::ReadyCommandFrontend);
impl UserMessageSink for Unnamed<'_> {
    fn write_message(&mut self, message: UserMessage) {
        self.0.write_message(message);
    }
    fn replay_queued(&mut self) {
        self.0.replay_queued();
    }
}
impl NamingReviewFrontend for Unnamed<'_> {}

/// `ready`'s check of what a launch with the same selectors would start.
pub(crate) async fn ready(
    engines: &Engines,
    invoker: &Session,
    agent: &AgentName,
    flags: &super::ready::ReadyCommandFlags,
    can_ask: bool,
    frontend: &mut dyn super::ready::ReadyCommandFrontend,
) -> Result<(), CommandError> {
    let (mut session, mut checkouts, mut guard) = (invoker.clone(), vec![], None);
    if let Some(target) = &flags.session_worktree {
        let (git, mut names) = (engines.git_engine.clone(), Unnamed(&mut *frontend));
        let plan = SessionCheckoutPlan::review(target, invoker, git.clone(), &mut names).await?;
        match plan.prepare(invoker, git, &mut names).await? {
            PreparedSession::Default(worktree) => {
                let path = worktree.path;
                session = Session::open_worktree_with_invoker_config(path.clone(), path, invoker)?;
            }
            PreparedSession::Project(prepared) => {
                checkouts = prepared.checkouts;
                guard = Some(prepared.guard);
            }
        }
    }
    let overlays = super::launch_policy::LaunchPolicy::parse_overlay_flags(&flags.overlay)?;
    let mut run = selected(engines, &session, agent, overlays, &checkouts)?;
    anchor_relative_overlays(&mut run.directory_overlays, invoker.working_dir())?;
    run.agent_flags = flags.agent_flags.clone();
    run.non_interactive = !can_ask;
    let engine = (*engines.agent_engine).clone();
    let engine = std::sync::Arc::new(engine.with_workspace_exclusion_session(invoker.clone()));
    let checked = check(&engine, &session, agent, &mut run, frontend).await;
    drop(guard);
    checked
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
