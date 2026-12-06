//! Stage 2: preparation. Side effects happen here, in one order, for every
//! caller: outputs, worktrees, the launch plan and its leases, the settings
//! profile, the image, credentials, context and the complete run options.
//! Each resource is handed to the [`LaunchTail`](super::tail::LaunchTail)
//! as soon as it exists, so a later failure still cleans it up.

use super::admit::{base_run_options, Admitted, Transport};
use super::tail::LaunchTail;
use super::{SessionLaunch, SessionLaunchFrontend};
use crate::command::commands::launch_policy::{
    apply_collected_overlays, settings_profile, LaunchPolicy,
};
use crate::command::commands::session_worktree::{
    prepare_project_session_worktrees, resolve_session_worktree,
};
use crate::command::commands::workspace_access;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::project::agent_launch;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::{AgentName, Session};
use crate::engine::agent::AgentRunOptions;
use crate::engine::auth::AgentCredentials;
use crate::engine::container::options::PlanMode;

/// The workspace session and everything the start stage needs.
pub(crate) struct Prepared {
    pub session: Session,
    pub run_opts: AgentRunOptions,
    pub credentials: AgentCredentials,
    pub acp: agent_launch::AcpPaths,
}

pub(crate) async fn prepare(
    engines: &Engines,
    invoker: &Session,
    intent: &SessionLaunch,
    admitted: &Admitted,
    tail: &mut LaunchTail,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Prepared, CommandError> {
    let runtime = engines.runtime.as_ref();
    let caps = runtime.capabilities();
    let agent = &admitted.agent;

    // Outputs: each attempt starts from an empty directory (WI 0137 §3).
    if let Some(dir) = &intent.output_dir {
        if !caps.arbitrary_host_mounts {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: "Persistent command outputs are unavailable on this runtime; \
                       /awman/output is not mounted."
                    .into(),
            });
        }
        // The command's own outputs directory exists (and is listed by the
        // API) whether or not this runtime can mount it.
        crate::data::fs::command_outputs::prepare_output_dir(dir, true).map_err(|e| {
            CommandError::Other(format!(
                "failed to prepare the outputs directory {}: {e}",
                dir.display()
            ))
        })?;
    }

    // Worktrees. A named project's are held by the tail until a container
    // owns them; a Default session's linked worktree is always kept.
    let mut checkouts = Vec::new();
    if let Some(target) = &intent.flags.session_worktree {
        if invoker.project_membership().is_some() {
            let prepared = prepare_project_session_worktrees(
                target,
                invoker,
                engines.git_engine.clone(),
                uuid::Uuid::new_v4(),
                frontend,
            )
            .await?;
            checkouts = prepared.checkouts;
            tail.hold_prelaunch(prepared.guard);
        } else {
            let worktree =
                resolve_session_worktree(target, invoker, engines.git_engine.clone(), frontend)
                    .await?;
            frontend.report_session_worktree(&worktree.path, worktree.branch.as_deref());
            tail.keep_worktree(worktree);
        }
    }

    // The workspace session the agent runs in, and the session whose
    // repository keys the agent image.
    let session = match (tail.worktree(), &admitted.scoped_dir) {
        (Some(worktree), _) => Session::open_worktree_with_invoker_config(
            worktree.path.clone(),
            worktree.path.clone(),
            invoker,
        )?,
        (None, Some(dir)) => invoker.scoped_to_directory(dir)?,
        (None, None) => invoker.clone(),
    };
    let image_session = match tail.worktree() {
        Some(worktree) => Session::open_worktree_with_invoker_config(
            worktree.invoker_root.clone(),
            worktree.invoker_root.clone(),
            invoker,
        )?,
        None => invoker.clone(),
    };

    // The final launch plan: re-resolved only when worktrees replaced the
    // admitted checkouts.
    let plan = if checkouts.is_empty() {
        admitted.plan.clone()
    } else {
        admitted.resolve_plan(engines, &session, checkouts).await?
    };
    tail.hold_leases(agent_launch::leases(&session, plan.as_deref(), runtime)?);
    let acp = agent_launch::acp_paths(plan.as_ref(), agent)?;
    LaunchPolicy::for_session(&session).warn_config(frontend);

    // Settings profile, entered against the run's base options.
    let base = base_run_options(intent, plan.clone(), admitted.launch_mode());
    tail.enter_profile(
        settings_profile::enter(
            &session,
            agent,
            &intent.flags.profile,
            &base,
            &admitted.definition,
            engines.runtime.clone(),
        )
        .await?,
    );

    // Image, then credentials. A queued project job launches the immutable
    // image it was admitted with, which was prepared before admission.
    if intent.admitted_project.is_none() {
        ensure_image(engines, &image_session, agent, frontend).await?;
    }
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: "Resolving agent credentials…".into(),
    });
    let credentials = super::credentials::launch_credentials_async(
        engines,
        &admitted.launch_engine,
        &session,
        plan.as_ref(),
        agent,
    )
    .await?;
    if let Some(warning) = credentials.warning {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: warning,
        });
    }
    let credentials = credentials.credentials;

    // Context, outputs and the read-only section, in that order. Context
    // resolution reads Git and creates directories, so it runs off the
    // executor and its messages are replayed after.
    let access = admitted.workspace_access();
    let (context_overlays, system_prompt) = {
        let session = session.clone();
        let git = engines.git_engine.clone();
        let specs = admitted.collected.context_overlays.clone();
        let agent = agent.clone();
        let identities = intent
            .admitted_project
            .as_ref()
            .map(|job| job.contexts.clone());
        let (resolved, messages) = super::off_executor(move || {
            let policy = LaunchPolicy::for_session(&session)
                .with_git(&git)
                .with_workspace_access(access);
            let policy = match identities {
                Some(identities) => policy.with_context_identities(identities),
                None => policy,
            };
            let mut messages = super::BufferedLaunchReports::default();
            let resolved =
                policy.resolve_context_overlays(&specs, &agent, None, None, &mut messages);
            Ok((resolved, messages))
        })
        .await?;
        messages.replay(frontend);
        resolved?
    };
    let mut command_mounts = Vec::new();
    let outputs_dir = intent
        .output_dir
        .as_ref()
        .filter(|_| caps.arbitrary_host_mounts);
    let system_prompt = match outputs_dir {
        Some(dir) => {
            command_mounts.push(crate::data::fs::command_outputs::output_dir_overlay(dir));
            Some(crate::engine::context_prompt::with_outputs_section(
                system_prompt,
                crate::engine::context_prompt::OutputsPromptRole::Prompt,
            ))
        }
        None => system_prompt,
    };
    let system_prompt = workspace_access::system_prompt_for_plan(
        access,
        system_prompt,
        outputs_dir.is_some(),
        &context_overlays,
        plan.as_deref(),
    );

    // The complete run options. `--plan` suppresses inherited yolo/auto.
    let mut run_opts = AgentRunOptions {
        native_session: intent.flags.profile.agent_session.clone(),
        profile_state: tail.profile_run_state(),
        command_secrets: engines.command_secrets(),
        yolo_authorized: intent.flags.yolo.explicit,
        plan: intent.flags.plan.then_some(PlanMode::Enabled),
        allow_docker: intent.flags.allow_docker,
        structured_output: intent.output_dir.is_some() || tail.has_profile(),
        command_mounts,
        system_prompt,
        context_overlays,
        image_tag_override: admitted.job_image_tag.clone(),
        // A granted fixed identity reaches the container as GIT_* env, over
        // any repository or global `user.name`. A read-only launch ignores it.
        grant_env: if access.is_read_only() {
            Vec::new()
        } else {
            use crate::command::commands::workflow_prerequisites as prerequisites;
            prerequisites::granted_fixed_identity(&prerequisites::policy_for(
                &session,
                &intent.prerequisites,
                None,
            ))
            .map(|identity| crate::engine::overlay::prerequisite_grants::identity_env(&identity))
            .unwrap_or_default()
        },
        ..base
    };
    // ACP sends the task as its first turn; interactive automation delivers
    // it once, guarded, after readiness.
    if admitted.transport == Transport::Acp || admitted.transport.withholds_task() {
        run_opts.initial_prompt = None;
    }
    admitted.policy.apply_modes(&mut run_opts);
    apply_collected_overlays(admitted.collected.clone(), &mut run_opts);

    if let Some(worktree) = tail.worktree() {
        run_opts.image_tag_override = Some(crate::data::image_tags::agent_image_tag(
            &worktree.invoker_root,
            agent.as_str(),
        ));
        crate::command::commands::session_worktree::anchor_relative_overlays(
            &mut run_opts.directory_overlays,
            invoker.working_dir(),
        )?;
        // The worktree's Git directory is part of the workspace: a read-only
        // launch must not commit or rewrite refs there.
        if let Some(mut overlay) = worktree
            .git_directory_overlay(engines.git_engine.clone())
            .await?
        {
            workspace_access::restrict_to_access(&mut overlay, access);
            run_opts.command_mounts.push(overlay);
        }
    }

    // Interactive automation mounts its execution-private lifecycle channel.
    run_opts.automation_channel = match tail.profile() {
        Some(profile) if admitted.transport.withholds_task() => {
            crate::command::automation::launch::prepare_channel(
                &session,
                &admitted.definition,
                profile,
                !caps.kit_declarative,
            )?
        }
        _ => None,
    };

    Ok(Prepared {
        session,
        run_opts,
        credentials,
        acp,
    })
}

/// Image readiness for a container-class runtime: a project's owned images,
/// otherwise the repository's agent image, built when missing or stale. A
/// kit runtime launches the kit `awman ready` prepared.
pub(crate) async fn ensure_image(
    engines: &Engines,
    image_session: &Session,
    agent: &AgentName,
    frontend: &mut dyn crate::command::commands::agent_setup::AgentLaunchFrontend,
) -> Result<(), CommandError> {
    if engines.runtime.capabilities().kit_declarative {
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!(
                "{} runtime active — using the agent kit prepared by `awman ready`",
                engines.runtime.display_name()
            ),
        });
        return Ok(());
    }
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: "Checking agent availability…".into(),
    });
    let engine = engines.agent_engine.as_ref();
    if agent_launch::ensure_owned_images(engine, image_session, agent, frontend).await? {
        return Ok(());
    }
    let mut adapter = crate::command::commands::agent_setup::AgentFrontendAdapter::new(frontend);
    engine
        .ensure_available_for_session(image_session, agent, &mut adapter)
        .await
        .map_err(CommandError::from)
}
