//! Everything that has to be true before a workflow can run: the persisted
//! state resume offer, the overlays and base image a phase needs, the
//! workflow mutations an isolated worktree implies, and `PreparedRun`, which
//! both the plain and the dynamic path hand to `execute_prepared`.
//!
//! Split out of `commands/exec_workflow.rs` by WI 0114 F-51. A child module
//! of `exec_workflow`, so it reaches that module's private items unchanged.

use super::merge_fix_prompt::{render_merge_fix_prompt, MergeFixPromptVars, MERGE_FIX_PROMPT_MD};
use super::*;
use crate::command::commands::worktree_lifecycle::{FinalizeOutcome, MergeFailure};
use crate::data::config::effective::EffectiveConfig;
use crate::data::project::ProjectErrorCode;
use crate::data::session::AgentName;
use crate::engine::workflow::{PhaseStepRef, RemediationAgentSpec};

pub(crate) fn notify_dynamic_unavailable(
    item: &WorkItemContext,
    reason: &str,
    frontend: &mut dyn ExecWorkflowCommandFrontend,
) -> Result<(), CommandError> {
    let identity = item.display_label();
    frontend.notify_dynamic_workflow_resume_unavailable(&identity, reason)
}

/// Report content drift without redesigning the saved workflow.
pub(crate) fn report_work_item_drift(
    current: &WorkItemContext,
    saved: &crate::data::workflow_state::WorkflowState,
    sink: &mut dyn UserMessageSink,
) {
    let text = match saved.work_item_content_hash.as_deref() {
        Some(hash) if hash != current.content_hash => Some(format!(
            "Work item {} changed since the saved workflow was designed; resuming the saved workflow.",
            current.key,
        )),
        None => Some(format!(
            "The saved workflow for work item {} has no content hash; change detection is unavailable.",
            current.key,
        )),
        _ => None,
    };
    if let Some(text) = text {
        sink.write_message(UserMessage {
            level: MessageLevel::Warning,
            text,
        });
    }
}

/// Emit the deprecation warning for `agent`, if its vendor has deprecated it.
///
/// The wording is the one per-agent table's
/// (`AgentDefinition::deprecation_note`, reached through
/// `LaunchPolicy::deprecation_warning`). This used to be a third hand-written
/// copy of the vendor deprecation text, alongside `chat`'s and `exec prompt`'s (F-32).
pub(crate) fn workflow_resume_start_points(
    dag: &crate::data::workflow_dag::WorkflowDag,
    state: &crate::data::workflow_state::WorkflowState,
) -> Vec<WorkflowResumeStep> {
    let Some(idx) = state.resume_stop_point(dag) else {
        return Vec::new();
    };
    let order = dag.topological_order();
    // `resume_stop_point` finds a `Failed`/`Cancelled` step when there is one,
    // and otherwise falls back to the first step that never succeeded — which
    // is what an interrupted or paused run leaves behind. Naming that second
    // case "the step that failed" would describe a failure that never happened.
    let stopped_role = match state.status_of(&order[idx]) {
        Some(crate::data::workflow_state::StepState::Failed { .. }) => "the step that failed",
        Some(crate::data::workflow_state::StepState::Cancelled) => "the step that was cancelled",
        _ => "the step the run stopped on",
    };
    let mut points = vec![WorkflowResumeStep {
        name: order[idx].clone(),
        role: stopped_role.to_string(),
    }];
    if idx > 0 {
        points.push(WorkflowResumeStep {
            name: order[idx - 1].clone(),
            role: "the step before it".to_string(),
        });
    }
    if let Some(next) = order.get(idx + 1) {
        points.push(WorkflowResumeStep {
            name: next.clone(),
            role: "the step after it".to_string(),
        });
    }
    points
}

/// Count of steps a saved state records as done.
pub(crate) fn completed_step_count(state: &crate::data::workflow_state::WorkflowState) -> usize {
    use crate::data::workflow_state::StepState;
    state
        .step_states
        .values()
        .filter(|s| matches!(s, StepState::Succeeded | StepState::Skipped))
        .count()
}

/// What the shared saved-state resume question decided (WI-0115 §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StateResumeOutcome {
    /// Carry on with the run. `resumed` is true when saved state was rewound,
    /// which also answers the existing-worktree question: the caller must not
    /// ask it again.
    Proceed { resumed: bool },
    /// The user cancelled the command at the prompt. Nothing was written and
    /// nothing was deleted.
    Cancelled,
}

/// Ask the shared workflow-resume question for whatever state `store` holds for
/// `(work_item, workflow_name)`, and apply the answer (WI-0115 §2).
///
/// One implementation for every caller — the plain path asks it before the
/// worktree is prepared, the dynamic path asks its own richer version before
/// the leader phase, and `execute_prepared` asks it for the runs that reach the
/// engine without either. Keeping the decision *and* its consequences here is
/// what stops "resume" meaning three subtly different things.
///
/// Applying the answer means: `ResumeFrom` rewinds the saved state and writes
/// it back so the engine restarts at the chosen step; `Fresh` deletes the state
/// file; `Cancel` touches nothing at all.
pub(crate) fn offer_state_resume(
    store: &crate::data::workflow_state_store::WorkflowStateStore,
    workflow: &Workflow,
    workflow_name: &str,
    work_item: Option<&WorkItemContext>,
    worktree_path: Option<&Path>,
    frontend: &mut dyn ExecWorkflowCommandFrontend,
) -> Result<StateResumeOutcome, CommandError> {
    let proceed = StateResumeOutcome::Proceed { resumed: false };
    let drop_state = |frontend: &mut dyn ExecWorkflowCommandFrontend| {
        if let Err(e) = store.delete_for_key(work_item.map(|wi| wi.key.as_str()), workflow_name) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("exec workflow: failed to delete workflow state file: {e}"),
            });
        }
    };

    let mut saved = match store.load_for_key(work_item.map(|wi| wi.key.as_str()), workflow_name) {
        Ok(Some(saved)) => saved,
        Ok(None) => return Ok(proceed),
        Err(e) => {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "exec workflow: failed to read workflow state file: {e}; starting fresh",
                ),
            });
            return Ok(proceed);
        }
    };

    if let Some(current) = work_item {
        current.validate_saved_identity(&saved)?;
    } else if saved.work_item_source_id.is_some()
        || saved.work_item_key.is_some()
        || saved.work_item.is_some()
    {
        return Err(CommandError::Other(
            "saved workflow belongs to a different work item; refusing to resume".into(),
        ));
    }

    let dag = match crate::data::workflow_dag::WorkflowDag::build(&workflow.steps) {
        Ok(dag) => dag,
        Err(e) => {
            // The saved state cannot be mapped onto the workflow as it stands
            // now; starting fresh is the only safe reading.
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "exec workflow: saved state cannot be matched to this workflow ({e}); \
                     starting fresh"
                ),
            });
            drop_state(frontend);
            return Ok(proceed);
        }
    };

    let start_points = workflow_resume_start_points(&dag, &saved);
    if start_points.is_empty() {
        if saved.needs_publication_retry() {
            frontend.write_message(UserMessage { level: MessageLevel::Info, text: "Retrying unfinished repository publication with the saved main-step progress; publication grants will be checked again".into() });
            return Ok(StateResumeOutcome::Proceed { resumed: true });
        }
        if frontend.continues_interrupted_run() {
            // The steps finished before a restart cut this command short.
            // Only what follows them is still owed.
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "Every step of '{workflow_name}' finished before the restart; \
                     not running them again."
                ),
            });
            return Ok(StateResumeOutcome::Proceed { resumed: true });
        }
        // Every step of the saved run succeeded. Resuming it would run
        // nothing, so retire the state rather than offer a choice that has
        // only one sane answer.
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!(
                "The saved run of '{workflow_name}' completed every step; starting fresh."
            ),
        });
        drop_state(frontend);
        return Ok(proceed);
    }

    let prompt = WorkflowResumePrompt::new(
        workflow_name.to_string(),
        work_item.and_then(|wi| wi.number),
        worktree_path.map(|p| p.to_path_buf()),
        false,
        completed_step_count(&saved),
        saved.step_states.len(),
        start_points,
    )
    .with_work_item_context(work_item);
    match frontend.ask_workflow_resume(&prompt)? {
        WorkflowResumeDecision::ResumeFrom(start) => {
            if let Some(current) = work_item {
                report_work_item_drift(current, &saved, frontend);
            }
            // Rewind before the engine loads the file, so a run that ended on
            // a failure or an abort — every step terminal — is runnable again.
            saved.rewind_to(&dag, &start);
            store.save(&saved).map_err(|e| {
                CommandError::Other(format!("rewinding the resumed workflow state: {e}"))
            })?;
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!("Resuming '{workflow_name}' from step '{start}'"),
            });
            Ok(StateResumeOutcome::Proceed { resumed: true })
        }
        WorkflowResumeDecision::Fresh => {
            drop_state(frontend);
            Ok(proceed)
        }
        WorkflowResumeDecision::Cancel => Ok(StateResumeOutcome::Cancelled),
    }
}

// ─── Shared workflow execution + dynamic preflight (WI-0092) ─────────────────

/// All state needed to execute a parsed workflow once the worktree, session,
/// context, and work item have been prepared. Both the non-dynamic path and
/// the dynamic leader path build one of these and hand it to
/// [`execute_prepared`], so workflow execution lives in exactly one place
/// (WI-0092 §10) — neither path recursively re-enters
/// `ExecWorkflowCommand::run_with_frontend`.
pub(crate) struct PreparedRun {
    /// A fresh dynamic run's identity, allocated before its leader launched.
    /// `None` lets the engine create or resume the ordinary persisted run.
    pub(crate) invocation_id: Option<uuid::Uuid>,
    pub(crate) workflow: Workflow,
    pub(crate) workflow_path: PathBuf,
    pub(crate) work_item_context: Option<WorkItemContext>,
    pub(crate) work_item_overlay: Option<TypedOverlay>,
    pub(crate) cli_typed: Vec<TypedOverlay>,
    /// The access admission admitted every agent with; the step factory
    /// launches each with the same.
    pub(crate) access: crate::command::commands::workflow_admission::WorkflowAccess,
    /// The definitions admission admitted every agent with (WI 0142): the
    /// step factory launches each from these, never re-reading the files.
    pub(crate) definitions: crate::command::commands::workflow_admission::AdmittedDefinitions,
    pub(crate) mount_path: PathBuf,
    pub(crate) worktree_path: Option<PathBuf>,
    pub(crate) worktree_lifecycle: Option<WorktreeLifecycle>,
    pub(crate) worktree_git_mount: Option<crate::data::git_layout::ProtectedGitMounts>,
    pub(crate) git_root_for_scope: PathBuf,
    pub(crate) cwd: PathBuf,
    /// The pre-worktree session. `execute_prepared` re-roots it at the worktree
    /// when `worktree_path` is set.
    pub(crate) original_session: Session,
    /// Skip the persisted-state resume prompt below. Set only by the dynamic
    /// resume path, which has already asked the user a strictly better version
    /// of the same question (WI-0115 §2).
    pub(crate) skip_state_resume_prompt: bool,
    /// The workflow was generated by a dynamic leader agent. Its
    /// `[teardown.publication]` requests are refused: agent-authored content
    /// never asks for credentials.
    pub(crate) agent_authored: bool,
    /// The run's workflow prerequisites (WI 0149): needs, report, grants and
    /// the redaction set. Grants live here for the run and nowhere else.
    pub(crate) prerequisites:
        Box<crate::command::commands::workflow_prerequisites::PreparedPrerequisites>,
    /// The invocation's sealed project workspace and its worktree set (WI
    /// 0045 §12). `None` for a Default session.
    pub(crate) project: Option<ProjectRun>,
}

/// A named-project workflow invocation: one immutable plan for every phase,
/// step, retry and remediation agent, plus the isolated worktrees (if any).
pub(crate) struct ProjectRun {
    pub(crate) plan: Arc<crate::data::project::ResolvedProjectWorkspace>,
    pub(crate) worktrees: Option<crate::command::commands::worktree_lifecycle::ProjectWorktreeSet>,
    /// Project use and writable-setup leases, released when the run ends.
    pub(crate) _leases: Vec<crate::data::project::ProjectUseLease>,
    /// Repository-context identities resolved once at admission and frozen
    /// for the leader, every step, retry and remediation (M4/F16): an agent
    /// that rewrites a bound repository's `origin` cannot redirect a later
    /// step's `/awman/context/repo*` mounts.
    pub(crate) contexts: crate::data::context::RepoContextIdentities,
    pub(crate) git_sources: super::publication::GitSources,
    /// The worktrees this attempt prepared, until a container owns them.
    pub(crate) prelaunch: Option<crate::command::project::worktree_guard::PrelaunchWorktreeGuard>,
}

impl ProjectRun {
    /// Open a named project's run: one immutable plan, resolved from the
    /// session pin and the prepared checkouts (worktrees substitute their
    /// binding's source at the same stable slug path) and preflighted for
    /// every agent the run launches, then the project's use (and writable
    /// setup) leases, held until the run ends so the project cannot be
    /// deleted or its settings edited under a live container (M3/F06).
    /// `None` for a Default session.
    pub(crate) fn open(
        engines: &Engines,
        session: &Session,
        access: crate::data::workspace::WorkspaceAccess,
        definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
        worktrees: Option<crate::command::commands::worktree_lifecycle::ProjectWorktreeSet>,
        prelaunch: Option<crate::command::project::worktree_guard::PrelaunchWorktreeGuard>,
    ) -> Result<Option<Self>, CommandError> {
        let checkouts = worktrees.as_ref().map_or(&[][..], |set| set.checkouts());
        let Some(plan) = super::project::resolve_workflow_plan(
            engines,
            session,
            access,
            checkouts,
            definitions,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            _leases: crate::command::project::agent_launch::leases(
                session,
                Some(&plan),
                engines.runtime.as_ref(),
            )?,
            contexts: Self::context_identities(session, engines)?,
            git_sources: super::publication::capture_sources(&plan, &engines.git_engine)?,
            plan,
            worktrees,
            prelaunch,
        }))
    }

    /// Set once a container of this run owns the checkouts.
    pub(crate) fn launch_marker(&self) -> crate::command::project::worktree_guard::LaunchMarker {
        self.prelaunch
            .as_ref()
            .map(crate::command::project::worktree_guard::PrelaunchWorktreeGuard::launch_marker)
            .unwrap_or_default()
    }

    /// Resolve the invocation's frozen repository-context identities.
    pub(crate) fn context_identities(
        session: &Session,
        engines: &Engines,
    ) -> Result<crate::data::context::RepoContextIdentities, CommandError> {
        crate::command::commands::launch_policy::LaunchPolicy::for_session(session)
            .with_git(&engines.git_engine)
            .resolve_context_identities()
    }
}

/// Execute the prepared workflow, mounting `output_dir` read-write at `/awman/output`
/// into every step container (WI 0137 §3). The directory is created when
/// missing and never cleared: a resumed workflow keeps the files of the steps
/// it keeps, and a rerun step overwrites its own.
impl ExecWorkflowCommand {
    pub(crate) async fn execute_prepared(
        &self,
        flags: &ExecWorkflowCommandFlags,
        prepared: PreparedRun,
        mut frontend: SharedWorkflowFrontend,
    ) -> Result<ExecWorkflowOutcome, CommandError> {
        let mut launch_engines = self.engines.clone();
        launch_engines.agent_engine = Arc::new(
            (*launch_engines.agent_engine)
                .clone()
                .with_workspace_exclusion_session(prepared.original_session.clone()),
        );
        let engines = &launch_engines;
        let container_identity = self.container_identity.as_ref();
        let durable_context_dir = self.durable_context_dir.as_deref();
        let image_root = self.image_root.as_deref();
        let workflow_state_root = self.workflow_state_root.as_deref();
        let managed_session = self.managed_session.as_ref();
        let cancel = &self.cancel;
        let output_dir = self.output_dir.as_deref();
        let settings_profile = self.settings_profile.as_ref();
        let profile_owner = self.profile_owner;
        let publication_owner = self.publication_owner;
        // Every workflow reaching here was admitted (`WorkflowAdmission::check`:
        // static, resumed and generated alike, a lease's workflow policy
        // included) under this access.
        if let Some(plan) = &prepared.worktree_git_mount {
            let checkout = prepared.mount_path.canonicalize().map_err(|e| {
                CommandError::Other(format!("cannot resolve workflow checkout: {e}"))
            })?;
            if plan.layout().checkout_root() != checkout {
                return Err(crate::engine::error::EngineError::UnsupportedGitLayout {
                    path: checkout,
                    reason: "the admitted Git plan names a different workflow checkout".into(),
                }
                .into());
            }
        }
        let workspace_access = prepared.access.command();
        let profiles = prepared.workflow.settings_profiles(settings_profile);
        if let Some(dir) = output_dir {
            crate::data::fs::command_outputs::prepare_output_dir(dir, false).map_err(|source| {
                crate::data::error::DataError::Io {
                    path: dir.to_path_buf(),
                    source,
                }
            })?;
        }
        let PreparedRun {
            invocation_id,
            mut workflow,
            workflow_path,
            work_item_context,
            work_item_overlay,
            cli_typed,
            access,
            definitions,
            mount_path,
            worktree_path,
            worktree_lifecycle,
            worktree_git_mount: _,
            git_root_for_scope,
            cwd,
            original_session,
            skip_state_resume_prompt,
            agent_authored,
            prerequisites,
            project,
        } = prepared;
        let project_plan = project.as_ref().map(|p| Arc::clone(&p.plan));
        // A named project's workflow state lives in private storage keyed by
        // the project and the run root, never in a bound repository (F04).
        let project_state_root = match (workflow_state_root, &project_plan) {
            (None, Some(plan)) => Some(
                crate::data::workflow_state_store::project_state_root(
                    original_session.env(),
                    plan.pin(),
                    worktree_path.as_deref().unwrap_or(&cwd),
                )
                .map_err(CommandError::from)?,
            ),
            _ => None,
        };
        // A run paused under an earlier project revision is never resumed
        // (F03); say so once and discard its saved progress.
        if let (Some(_), Some(plan)) = (&project_state_root, &project_plan) {
            let superseded = crate::data::workflow_state_store::discard_superseded_project_states(
                original_session.env(),
                plan.pin(),
                worktree_path.as_deref().unwrap_or(&cwd),
            )
            .map_err(CommandError::from)?;
            if superseded {
                frontend.with(|frontend| {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: "a paused run of this workflow was not resumed because the project's settings or repositories changed since it started; starting from the beginning".into(),
                });
            });
            }
        }
        let workflow_state_root = workflow_state_root.or(project_state_root.as_deref());
        // Keep the project leases until this run returns (M3/F06).
        let (project_worktrees, _project_leases, project_contexts, publication_sources, prelaunch) =
            match project {
                Some(p) => (
                    p.worktrees,
                    p._leases,
                    Some(p.contexts),
                    p.git_sources,
                    p.prelaunch,
                ),
                None => (None, Vec::new(), None, Default::default(), None),
            };
        // Every container this run starts sets this; until then an early return
        // cleans up through `prelaunch`.
        let launched = prelaunch
            .as_ref()
            .map(crate::command::project::worktree_guard::PrelaunchWorktreeGuard::launch_marker)
            .unwrap_or_default();
        // Each entry's `repo`/`repos` scope, for its container and its view.
        let setup_scopes = super::phase_container::PhaseRepoScope::setup(&workflow);
        let teardown_scopes = super::phase_container::PhaseRepoScope::teardown(&workflow);
        let phase_cli_typed = cli_typed.clone();
        let phase_command_mounts: Vec<_> = work_item_overlay
            .as_ref()
            .and_then(|overlay| match overlay {
                TypedOverlay::Directory(directory) => Some(directory.clone()),
                _ => None,
            })
            .into_iter()
            .collect();
        let mut prerequisites = prerequisites;
        // The pre-teardown re-check probes the checkout the steps really mount.
        prerequisites.flow.set_worktree(worktree_path.clone());

        // Resolved from the invoking session: the worktree session's config is
        // whatever was committed on the branch, not what the user has now.
        let finalize_policy = finalize_policy(flags, &original_session);

        // When the run is inside an isolated worktree (--worktree, or implied by
        // --yolo/--dynamic), any `checkout_create_branch` setup step is redundant:
        // the worktree already put the run on its own branch. Skip-and-warn, not
        // a failure.
        if worktree_path.is_some() {
            frontend
                .with(|frontend| skip_checkout_branch_steps_in_worktree(&mut workflow, frontend));
        }

        // 5b. Detect a persisted workflow-state file and ask the user where to
        //     pick it up (WI-0115 §2). The check uses the session_root the engine
        //     will pick up below — the worktree path when --worktree is active,
        //     otherwise cwd. A caller that supplied `workflow_state_root` keeps
        //     its state file out of the session root entirely, so the resume check
        //     must look where the engine will actually read and write it.
        //
        //     `skip_state_resume_prompt` is set by the paths that already asked
        //     this question before anything was created on disk — the plain path
        //     ahead of `WorktreeLifecycle::prepare`, and the dynamic resume path
        //     ahead of the leader phase. This is the fallback site for the runs
        //     that reach the engine without either.
        if !skip_state_resume_prompt {
            let session_root_for_state = worktree_path.as_deref().unwrap_or(&cwd).to_path_buf();
            let git_root_for_state = match workflow_state_root {
                Some(root) => root.to_path_buf(),
                None => session_root_for_state,
            };
            let store = crate::data::workflow_state_store::WorkflowStateStore::at_git_root(
                git_root_for_state,
            );
            let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
            let decision = frontend.with(|frontend| {
                offer_state_resume(
                    &store,
                    &workflow,
                    &workflow_name,
                    work_item_context.as_ref(),
                    worktree_path.as_deref(),
                    frontend,
                )
            })?;
            if decision == StateResumeOutcome::Cancelled {
                frontend.with(|frontend| {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: "exec workflow: cancelled; the saved run is unchanged.".to_string(),
                    })
                });
                return Ok(ExecWorkflowOutcome {
                    leader_verdict: None,
                    prerequisites: None,
                    workflow: workflow_name,
                    exit_code: None,
                    worktree_used: worktree_path.is_some(),
                });
            }
        }

        // A recreated checkout is not the one recorded by a saved run, even if
        // the filesystem immediately reuses its inode. Check creation ownership
        // after the resume decision (Fresh deletes state), before any runtime work.
        if invocation_id.is_none()
            && project_plan.is_some()
            && prelaunch.as_ref().is_some_and(|guard| guard.has_created())
        {
            let root = workflow_state_root.ok_or(CommandError::ProjectPlanMissing)?;
            let store = crate::data::workflow_state_store::WorkflowStateStore::at_git_root(root);
            if store
                .load_for_key(
                    work_item_context.as_ref().map(|item| item.key.as_str()),
                    &crate::engine::workflow::workflow_name_for(&workflow),
                )?
                .is_some()
            {
                return Err(CommandError::Other(
                "project checkout map changed: a worktree was recreated; refusing to resume; start a fresh workflow run after reviewing the current prerequisites".into(),
            ));
            }
        }

        // 6. Set PTY active — queues user messages during the engine run.
        frontend.set_pty_active(true);
        let shared = frontend.clone();

        let flags_arc = Arc::new(flags.clone());

        // `agents.flags` come from the invoking session, captured before it is
        // swapped for the worktree session below. `--agent-flag` targets the
        // workflow's default agent: the workflow `agent` field, else `--agent`,
        // else config — the agent a step runs when it names none.
        let workflow_agent_flags = super::factory::workflow_agent_flags(
            &original_session,
            workflow.agent.clone().or_else(|| flags.agent.clone()),
            flags.agent_flags.clone(),
        );

        // A merge-fix agent (after a failed merge-back) mounts the parent
        // checkout, not the worktree, so keep the invoking session to re-root it
        // there; it is moved into the worktree session below.
        let merge_fix_invoker = worktree_lifecycle
            .as_ref()
            .map(|_| original_session.clone());
        let merge_fix_work_item = work_item_context.clone();

        // 8. Build the session for the engine.
        // When a worktree is active, re-root the session at the worktree so
        // that `build_options` mounts the worktree checkout, not the main repo.
        let mut session = if let Some(ref wt) = worktree_path {
            let git_root_for_session = wt.clone();
            // The invoker's builtin block, default agent, env and global config
            // carry over: the worktree checkout lacks uncommitted edits.
            match Session::open_worktree_for(wt.clone(), git_root_for_session, &original_session) {
                Ok(s) => s,
                Err(e) => {
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: failed to open worktree session: {e}"),
                    });
                    return Err(e.into());
                }
            }
        } else if project_plan.is_none()
            && mount_path != original_session.git_root()
            && !original_session
                .workspace_exclusion_declarations()
                .map_err(crate::data::error::DataError::from)?
                .is_empty()
        {
            original_session.scoped_to_directory(&mount_path)?
        } else {
            original_session
        };
        session.set_flags(workflow_flag_config(flags));
        session.add_overrides(workflow_flag_overrides(flags))?;

        {
            let (engines, session, workflow, plan, mount, cli, shared) = (
                engines.clone(),
                session.clone(),
                workflow.clone(),
                project_plan.clone(),
                mount_path.clone(),
                cli_typed.clone(),
                shared.clone(),
            );
            let source = flags.overlay_source;
            super::factory::buffered_off_executor(
                move |reports| {
                    super::exclusions::preflight(
                        super::exclusions::Preflight {
                            engines: &engines,
                            session: &session,
                            workflow: &workflow,
                            plan: plan.as_ref(),
                            default_root: &mount,
                            access,
                            cli: &cli,
                            caller_source: source,
                        },
                        reports,
                    )
                },
                |reports| reports.replay(&mut **shared.lock().unwrap()),
            )
            .await??;
        }

        // 9. Run the engine with three-phase coordination.
        let yolo = flags.yolo;
        let setup_steps: Vec<crate::data::workflow_definition::SetupStep> =
            workflow.setup.iter().map(|e| e.step.clone()).collect();
        let teardown_steps: Vec<crate::data::workflow_definition::TeardownStep> =
            workflow.teardown.iter().map(|e| e.step.clone()).collect();
        let setup_entry_overlays: Vec<Option<Vec<String>>> =
            workflow.setup.iter().map(|e| e.overlays.clone()).collect();
        let setup_abort_flags: Vec<bool> =
            workflow.setup.iter().map(|e| e.abort_on_failure).collect();
        let setup_on_failure_configs: Vec<
            Option<crate::data::workflow_definition::RemediationConfig>,
        > = workflow
            .setup
            .iter()
            .map(|e| e.on_failure.clone())
            .collect();
        let teardown_entry_overlays: Vec<Option<Vec<String>>> = workflow
            .teardown
            .iter()
            .map(|e| e.overlays.clone())
            .collect();
        let teardown_on_failure_configs: Vec<
            Option<crate::data::workflow_definition::RemediationConfig>,
        > = workflow
            .teardown
            .iter()
            .map(|e| e.on_failure.clone())
            .collect();
        let teardown_abort_flags: Vec<bool> = workflow
            .teardown
            .iter()
            .map(|e| e.abort_on_failure)
            .collect();
        let teardown_on_failure = workflow.teardown_on_failure;
        let engine_work_item_context = work_item_context.clone();
        let workflow_overlays_for_factory = workflow.overlays.clone();
        let active_workflow_context_permission = session
            .collected_overlays_from(
                cli_typed.clone(),
                flags.overlay_source,
                workflow_overlays_for_factory.as_deref(),
                None,
            )
            .ok()
            .and_then(|collected| {
                collected
                    .context_overlays
                    .into_iter()
                    .find(|c| c.scope == crate::engine::overlay::ContextScope::Workflow)
                    .map(|c| c.permission)
            });
        // The engine outlives this block: a merge-fix agent after the worktree
        // finalize runs through its agent launch path.
        let (engine_result, step_counts, mut engine) = {
            let project_identity = match (&project_plan, &project_contexts) {
                (Some(plan), Some(contexts)) => Some(super::resume_project::project_run_identity(
                    plan,
                    contexts,
                    &prerequisites,
                    engines,
                    plan.pin().setup_root.path(),
                    resolve_phase_image(
                        &session,
                        plan.pin().setup_root.path(),
                        engines.runtime.capabilities().image_acquisition,
                    ),
                    &workflow,
                )?),
                _ => None,
            };
            let proxy = shared.clone();
            let factory = CommandLayerFactory {
                workspace_session: session.clone(),
                workspaces: Default::default(),
                host_settings: self.host_settings.clone(),
                cancel: cancel.clone(),
                settings_profile: settings_profile.cloned(),
                profiles: Default::default(),
                shared: shared.clone(),
                engines: engines.clone(),
                flags: Arc::clone(&flags_arc),
                cli_typed_overlays: cli_typed.clone(),
                work_item_context,
                work_item_overlay,
                image_git_root: git_root_for_scope.clone(),
                workflow_overlays: workflow_overlays_for_factory,
                container_identity: container_identity.cloned(),
                unattended: shared.with(|f| self.unattended(f)),
                durable_context_dir: durable_context_dir.map(Path::to_path_buf),
                agent_flags: workflow_agent_flags,
                output_dir: output_dir.map(Path::to_path_buf),
                access,
                definitions,
                grant_env: crate::engine::overlay::prerequisite_grants::agent_container_env(
                    &prerequisites.grants,
                ),
                project_plan: project_plan.clone(),
                project_contexts,
                launched: launched.clone(),
                ping_excluded_roots: {
                    let mut roots = crate::command::launch::credentials::ping_excluded_roots(
                        &session,
                        project_plan.as_deref(),
                    );
                    roots.push(git_root_for_scope.clone());
                    roots
                },
            };
            let publication_grants = match &project_plan {
                Some(plan) => super::publication::prepare_requests(
                    &workflow,
                    plan,
                    publication_owner,
                    agent_authored,
                    &mut **shared.lock().unwrap(),
                )?,
                None => Vec::new(),
            };
            let cleanup_workflow = workflow.clone();
            let cleanup_work_item_context = engine_work_item_context.clone();
            let spec = crate::engine::workflow::WorkflowSpec::new(workflow)
                .with_project_run(project_identity)
                .with_invocation_id(invocation_id)
                .with_work_item_context(engine_work_item_context)
                .with_state_root(workflow_state_root.map(Path::to_path_buf))
                // poll_ci runs on the host with the granted token, never the
                // ambient GITHUB_TOKEN.
                .with_ci_token(
                    prerequisites
                        .remote("origin")
                        .and_then(|remote| prerequisites.grants.token_for_remote(&remote)),
                );
            let deps = crate::engine::workflow::WorkflowEngineDeps {
                frontend: proxy.into_workflow_frontend(),
                agent_factory: Box::new(factory),
            };
            // A new leader has already committed this command to a fresh run.
            // Never adopt stale state (and its scratch) after planning completes.
            let initialized = if invocation_id.is_some() {
                WorkflowEngine::new(&session, spec, deps)
            } else {
                WorkflowEngine::resume(&session, spec, deps).await
            };
            let mut engine = match initialized {
                Ok(eng) => eng,
                Err(e) => {
                    let err = CommandError::from(e);
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: failed to initialize workflow engine: {err}"),
                    });
                    return Err(err);
                }
            };
            if let Some(callback) = &self.workflow_started {
                let store = match workflow_state_root {
                    Some(root) => {
                        crate::data::workflow_state_store::WorkflowStateStore::at_git_root(
                            root.to_path_buf(),
                        )
                    }
                    None => crate::data::workflow_state_store::WorkflowStateStore::new(&session),
                };
                let state_path = store.state_path_for_key(
                    engine.state().work_item_key.as_deref(),
                    &engine.state().workflow_name,
                )?;
                callback(&workflow_path, &state_path);
            }
            if let Some(plan) = &project_plan {
                engine.retain_secondary_checkouts(
                    &plan
                        .repos()
                        .iter()
                        .filter(|r| !r.is_primary)
                        .map(
                            |r| {
                                crate::data::project::publication::RepoPublicationOutcome {
                            binding: r.binding,
                            slug: r.slug.to_string(),
                            status:
                                crate::data::project::publication::PublicationStatus::NotRequested,
                            retained_checkout: Some(r.host_path.display().to_string()),
                            last_published: None,
                        }
                            },
                        )
                        .collect::<Vec<_>>(),
                )?;
                engine.bind_publications(&super::publication::targets(&cleanup_workflow, plan))?;
            }
            // Decision Q3: a frontend viewing this session sees the run's
            // progress through `SessionState`, mirrored by the engine after every
            // persist (WI 0114 F-22).
            if let Some(session) = managed_session {
                engine = engine.mirror_into_session(Arc::clone(session));
            }
            engine.set_yolo(yolo);
            engine.set_non_interactive(flags.non_interactive);
            engine.set_ci_destination(prerequisites.remote("origin").map(|r| r.redacted));
            engine.set_ci_host_binaries(prerequisites.flow.options().custom_agent_binaries.clone());
            engine.set_cancellation(cancel.clone());
            engine.set_parallel_group_prompts(crate::command::prompts::parallel_group_prompts());
            engine.set_workflow_context_permission(active_workflow_context_permission);
            if let Err(e) = engine.declare_phase_steps(&setup_steps, &teardown_steps) {
                shared.lock().unwrap().write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("exec workflow: failed to declare phase steps: {e}"),
                });
                return Err(CommandError::from(e));
            }

            // The commit_changes identity is a workflow prerequisite (WI 0149): it
            // was checked against what the container sees, and granted, before
            // the run started. The run's one redaction set covers every granted
            // token in step output and failure files.
            engine.set_redaction(prerequisites.redaction.clone());
            let mut step_command_options: Vec<(
                (PhaseKind, usize),
                crate::engine::workflow::step_commands::StepCommandOptions,
            )> = Vec::new();

            // PTY presentation is independent of whether an answer profile is
            // supplied. Secret-bearing phase output keeps its redacted path.
            let interactive_phase_steps = prerequisites.redaction.is_empty()
                && !flags.non_interactive
                && (self.preset_answers.is_some()
                    || shared.lock().unwrap().supports_interactive_recovery());

            shared.lock().unwrap().record_cancel_cleanup(
                &crate::data::workflow_cleanup::WorkflowCleanup {
                    workflow: cleanup_workflow.clone(),
                    work_item: None,
                    work_item_context: cleanup_work_item_context,
                    workdir: session.working_dir().to_path_buf(),
                    mount_path: mount_path.clone(),
                    state_root: workflow_state_root.map(Path::to_path_buf),
                    image: resolve_phase_image(
                        &session,
                        image_root.unwrap_or(&git_root_for_scope),
                        engines.runtime.capabilities().image_acquisition,
                    ),
                    cli_overlays: phase_cli_typed.clone(),
                    worktree_git_mount: None,
                    project_plan: project_plan.as_ref().map(|plan| plan.to_persisted()),
                },
            )?;

            // Recover the workflow's profiles that a crashed earlier run left claimed
            // before any step enters one, exactly as chat and exec prompt do on entry.
            if profile_owner && !profiles.is_empty() {
                crate::command::commands::launch_policy::profile_recovery::ProfileRecovery::new(
                    engines,
                )
                .recover_requested(&session, None, &profiles)
                .await?;
            }

            // === SETUP PHASE ===
            //
            // Each setup entry runs in its own container built from THAT
            // entry's overlays only (WI-0082): per-step isolation matters
            // because, e.g. an entry asking for `env(GITHUB_TOKEN)` must not
            // leak that token into a sibling entry that only asked for
            // `ssh()`. Container start/stop cost is amortized acceptably by
            // the small number of setup steps in real workflows.
            let mut setup_failed = false;
            let mut setup_error = None;
            if !setup_steps.is_empty() && !engine.state().setup_completed {
                let base_image = resolve_phase_image(
                    &session,
                    image_root.unwrap_or(&git_root_for_scope),
                    engines.runtime.capabilities().image_acquisition,
                );
                let mut resolved = resolve_phase_overlays(
                    engines,
                    &session,
                    &phase_cli_typed,
                    &phase_command_mounts,
                    &setup_entry_overlays,
                    flags.overlay_source,
                    &base_image,
                );
                // Grant overlays go after the user's and the step's own, and only
                // to the step kinds that receive grants (pull_branch, clone_repo).
                // `_setup_grants` keeps their scratch files alive for the phase.
                let (_setup_grants, setup_options) = apply_grant_overlays(
                    engines,
                    &prerequisites,
                    PhaseKind::Setup,
                    &setup_grant_kinds(&setup_steps),
                    &mut resolved,
                    &base_image,
                    &mut **shared.lock().unwrap(),
                );
                step_command_options.extend(setup_options);
                engine.set_phase_step_command_options(step_command_options.clone());

                // A bad overlay on ANY entry aborts the whole phase before
                // any container starts — otherwise earlier steps would have
                // already mutated the workspace.
                if let Some(e) = resolved.iter().find_map(|r| r.as_ref().err()) {
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: {e}"),
                    });
                    setup_failed = true;
                }

                if !setup_failed {
                    let runtime = Arc::clone(
                        engines
                            .require_container_runtime()
                            .map_err(CommandError::from)?,
                    );
                    let mount = mount_path.clone();
                    let base = base_image.clone();
                    let shared_for_factory = shared.clone();
                    let setup_result = tokio::task::block_in_place(|| {
                        let factory = |step: &PhaseStepRef| -> Result<
                            Box<dyn crate::engine::agent_runtime::background::AgentExec>,
                            EngineError,
                        > {
                            let idx = step.index;
                            let (overlays, env) = resolved
                                .get(idx)
                                .ok_or_else(|| {
                                    EngineError::Other(format!(
                                    "internal: missing pre-resolved overlays for setup step {idx}",
                                ))
                                })?
                                .as_ref()
                                .map_err(|e| EngineError::Other(e.to_string()))?;
                            let factory = super::phase_container::PhaseContainerFactory {
                                engine: engines.runtime.as_ref(),
                                runtime: &runtime,
                                frontend: &shared_for_factory,
                                agent_engine: &engines.agent_engine,
                                session: &session,
                                image: &base,
                                workdir: &mount,
                                interactive: interactive_phase_steps,
                                secret_env: _setup_grants
                                    .iter()
                                    .find(|(i, _)| *i == idx)
                                    .map_or(&[], |(_, g)| g.secret_env.as_slice()),
                                transport: _setup_grants
                                    .iter()
                                    .find(|(i, _)| *i == idx)
                                    .and_then(|(_, g)| g.transport.as_ref()),
                                git_cache_seed: _setup_grants
                                    .iter()
                                    .find(|(i, _)| *i == idx)
                                    .and_then(|(_, g)| g.git_cache_seed.as_ref()),
                                project: project_plan.as_ref().map(|plan| {
                                    super::phase_container::PhaseProject {
                                        plan,
                                        scopes: match step.kind {
                                            PhaseKind::Setup => &setup_scopes,
                                            PhaseKind::Teardown => &teardown_scopes,
                                        },
                                        read_only: workspace_access.is_read_only() || flags.plan,
                                    }
                                }),
                                launched: &launched,
                            };
                            factory.build(step, env, overlays)
                        };
                        let r = engine.run_phase(
                            PhaseKind::Setup,
                            &setup_steps,
                            &setup_abort_flags,
                            &setup_on_failure_configs,
                            factory,
                        );
                        match &r {
                            Err(e) => {
                                shared_for_factory
                                    .lock()
                                    .unwrap()
                                    .write_message(UserMessage {
                                        level: MessageLevel::Error,
                                        text: format!("exec workflow: setup phase failed: {e}"),
                                    })
                            }
                            // An `abort_on_failure` setup step no longer comes
                            // back as an `Err` — the phase runner reports it in
                            // the outcome (F-34) — so say the same thing here.
                            Ok(outcome) if outcome.aborted => shared_for_factory
                                .lock()
                                .unwrap()
                                .write_message(UserMessage {
                                    level: MessageLevel::Error,
                                    text: "exec workflow: setup phase failed (abort_on_failure)"
                                        .to_string(),
                                }),
                            Ok(_) => {}
                        }
                        r
                    });
                    match setup_result {
                        Ok(outcome) => setup_failed = outcome.aborted,
                        Err(error) => {
                            setup_failed = true;
                            setup_error = Some(error);
                        }
                    }
                }
            }

            // === MAIN PHASE ===
            //
            // A cancel during setup stops the phase before its next step; the
            // main phase then never starts and the run ends cancelled. The cancel
            // takes precedence over a setup failure it caused or raced.
            let result = if engine.cancel_requested() {
                engine.cancel_run().await
            } else if setup_failed {
                Err(crate::engine::error::EngineError::Container(
                    match setup_error {
                        Some(error) => {
                            format!("setup phase failed; main workflow not started: {error}")
                        }
                        None => "setup phase failed; main workflow not started".into(),
                    },
                ))
            } else {
                engine.run_to_completion().await
            };
            if profile_owner {
                if let Err(error) =
                    crate::command::commands::launch_policy::profile_recovery::ProfileRecovery::new(
                        engines,
                    )
                    .reconcile_repository(&session)
                    .await
                {
                    tracing::warn!(%error,"workflow profile cleanup remains pending");
                }
            }
            // A runtime wait error may race the token too. Reconcile before
            // deciding which teardown policy to apply, rather than after cleanup.
            let result =
                if engine.cancel_requested() && !matches!(result, Ok(WorkflowOutcome::Cancelled)) {
                    engine.cancel_run().await
                } else {
                    result
                };
            let cancelled = matches!(result, Ok(WorkflowOutcome::Cancelled));

            let workflow_succeeded = matches!(
                result,
                Ok(WorkflowOutcome::Completed) | Ok(WorkflowOutcome::CompletedTeardownFailed)
            );

            // === TEARDOWN PHASE ===
            //
            // Same per-entry container pattern as setup: overlays are
            // pre-resolved via `resolve_phase_overlays` and the factory
            // indexes into the results. Unlike setup, no upfront abort
            // gate — per-entry overlay errors flow through the factory and
            // `run_teardown` handles them as per-step failures (best-effort).
            //
            // If the setup or main phase triggered abort_on_failure,
            // teardown is skipped regardless of teardown_on_failure.
            //
            // A cancelled run tears down, in cancelled mode: push, pull
            // request and CI-poll steps are skipped, cleanup steps still run
            // (without `on_failure` remediation). Not when an agent could not
            // be stopped: it may still be changing the workspace. And not when
            // the run's lease has ended: the session is the next owner's.
            let mut teardown_outcome = crate::engine::workflow::PhaseOutcome::default();
            let mut teardown_error = None;
            if cancelled && !teardown_steps.is_empty() && engine.agent_not_stopped() {
                shared.lock().unwrap().keep_cancel_cleanup();
            }
            if !teardown_steps.is_empty() && !engine.abort_on_failure_triggered() {
                let should_run = (cancelled || teardown_on_failure || workflow_succeeded)
                    && engines.runtime.may_launch().is_ok();
                if should_run {
                    let base_image = resolve_phase_image(
                        &session,
                        image_root.unwrap_or(&git_root_for_scope),
                        engines.runtime.capabilities().image_acquisition,
                    );
                    // Re-check the prerequisites without prompting (WI 0149 §3):
                    // a granted env var may have gone, and a `refresh:
                    // "beforeTeardown"` token command runs again. Gaps become one
                    // warning here rather than N step failures. A cancelled
                    // teardown skips push, PR and poll_ci, so it skips this too.
                    if !cancelled {
                        let crate::command::commands::workflow_prerequisites::PreparedPrerequisites {
                        flow,
                        needs,
                        grants,
                        redaction,
                        remotes,
                        ..
                    } = &mut *prerequisites;
                        let report = flow.recheck_before_teardown(
                            needs,
                            grants,
                            redaction,
                            &mut **shared.lock().unwrap(),
                        );
                        if let Some(session) = managed_session {
                            session
                                .write()
                                .await
                                .state_mut()
                                .record_workflow_prerequisites(report);
                        }
                        engine.set_ci_token(
                            remotes
                                .get("origin")
                                .and_then(|remote| grants.token_for_remote(remote)),
                        );
                    }
                    if cancelled {
                        // Credentials go; the run's fixed identity is not one, and
                        // cleanup containers commit as every other container did.
                        prerequisites.grants =
                            crate::engine::workflow::prerequisite_grants::PrerequisiteGrants {
                                run_identity: prerequisites.grants.run_identity.take(),
                                ..Default::default()
                            };
                        engine.set_ci_token(None);
                    }
                    let mut resolved = resolve_phase_overlays(
                        engines,
                        &session,
                        &phase_cli_typed,
                        &phase_command_mounts,
                        &teardown_entry_overlays,
                        flags.overlay_source,
                        &base_image,
                    );
                    // `_teardown_grants` keeps the grant scratch files (the
                    // writable known_hosts copy) alive until the phase ends.
                    let mut primary_grant_kinds = teardown_grant_kinds(&teardown_steps);
                    if let Some(plan) = &project_plan {
                        for (index, _) in super::publication::targets(&cleanup_workflow, plan) {
                            primary_grant_kinds[index] = (
                                crate::data::workflow_prerequisites::PrerequisiteStepKind::RunShell,
                                None,
                            );
                        }
                    }
                    let (_teardown_grants, teardown_options) = apply_grant_overlays(
                        engines,
                        &prerequisites,
                        PhaseKind::Teardown,
                        &primary_grant_kinds,
                        &mut resolved,
                        &base_image,
                        &mut **shared.lock().unwrap(),
                    );
                    step_command_options.extend(teardown_options);
                    engine.set_phase_step_command_options(step_command_options.clone());
                    let runtime = Arc::clone(
                        engines
                            .require_container_runtime()
                            .map_err(CommandError::from)?,
                    );
                    let mount = mount_path.clone();
                    let engine_publication_bindings = engine.state().publication_bindings.clone();
                    let torn_down = tokio::task::block_in_place(|| {
                        let factory = |step: &PhaseStepRef| -> Result<
                            Box<dyn crate::engine::agent_runtime::background::AgentExec>,
                            EngineError,
                        > {
                            let idx = step.index;
                            let (overlays, env) = resolved
                            .get(idx)
                            .ok_or_else(|| {
                                EngineError::Other(format!(
                                    "internal: missing pre-resolved overlays for teardown step {idx}",
                                ))
                            })?
                            .as_ref()
                            .map_err(|e| EngineError::Other(e.to_string()))?;
                            let factory = super::phase_container::PhaseContainerFactory {
                                engine: engines.runtime.as_ref(),
                                runtime: &runtime,
                                frontend: &shared,
                                agent_engine: &engines.agent_engine,
                                session: &session,
                                image: &base_image,
                                workdir: &mount,
                                interactive: interactive_phase_steps,
                                secret_env: _teardown_grants
                                    .iter()
                                    .find(|(i, _)| *i == idx)
                                    .map_or(&[], |(_, g)| g.secret_env.as_slice()),
                                transport: _teardown_grants
                                    .iter()
                                    .find(|(i, _)| *i == idx)
                                    .and_then(|(_, g)| g.transport.as_ref()),
                                git_cache_seed: _teardown_grants
                                    .iter()
                                    .find(|(i, _)| *i == idx)
                                    .and_then(|(_, g)| g.git_cache_seed.as_ref()),
                                project: project_plan.as_ref().map(|plan| {
                                    super::phase_container::PhaseProject {
                                        plan,
                                        scopes: match step.kind {
                                            PhaseKind::Setup => &setup_scopes,
                                            PhaseKind::Teardown => &teardown_scopes,
                                        },
                                        read_only: workspace_access.is_read_only() || flags.plan,
                                    }
                                }),
                                launched: &launched,
                            };
                            if let Some(plan) = &project_plan {
                                if engine_publication_bindings.contains_key(&idx) {
                                    return super::publication::build(
                                        engines,
                                        &session,
                                        &prerequisites,
                                        publication_owner,
                                        plan,
                                        &publication_sources,
                                        &publication_grants,
                                        &cleanup_workflow.teardown[idx],
                                        &factory,
                                        step,
                                    );
                                }
                            }
                            factory.build(step, env, overlays)
                        };
                        if cancelled {
                            engine.run_teardown_cancelled(
                                &teardown_steps,
                                &teardown_abort_flags,
                                factory,
                            )
                        } else {
                            engine.run_phase(
                                PhaseKind::Teardown,
                                &teardown_steps,
                                &teardown_abort_flags,
                                &teardown_on_failure_configs,
                                factory,
                            )
                        }
                    });
                    match torn_down {
                        Ok(outcome) => teardown_outcome = outcome,
                        Err(error) => {
                            shared.lock().unwrap().write_message(UserMessage {
                                level: MessageLevel::Error,
                                text: format!("exec workflow: teardown phase failed: {error}"),
                            });
                            teardown_error = Some(error);
                        }
                    }
                }
            }

            // A cancel that arrived during a normal teardown (its publishing steps
            // were then skipped) cancels the run: the command had not finished.
            // So does one that arrived after the main phase with no teardown to
            // run; only a command that finished first keeps its result.
            let cancelled_late = !cancelled
                && (teardown_outcome.cancelled || engine.cancel_requested())
                && !engine.abort_on_failure_triggered();
            // If any teardown step failed, promote the result to
            // CompletedTeardownFailed so post-workflow flows know.
            let result = if cancelled_late {
                engine.cancel_run().await
            } else if let (true, Some(error)) = (workflow_succeeded, teardown_error) {
                Err(error)
            } else if (teardown_outcome.aborted || teardown_outcome.any_failed)
                && workflow_succeeded
            {
                shared.lock().unwrap().write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: "Workflow completed but one or more teardown steps failed".into(),
                });
                Ok(WorkflowOutcome::CompletedTeardownFailed)
            } else {
                result
            };
            // Secondary publication outcomes are per repository: they are reported
            // in the repository summary and never change the primary's result.
            if teardown_outcome.secondary_publication_failed && !cancelled_late {
                shared.lock().unwrap().write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: "one or more secondary repositories were not published; \
                       see the repository summary"
                        .into(),
                });
            }

            // If teardown didn't run (no teardown steps, or skipped on failure)
            // the engine's current_phase still reads Main — promote it to Done
            // so persisted state reflects completion.
            if !matches!(
                engine.state().current_phase,
                crate::data::workflow_state::WorkflowPhase::Done
            ) {
                if let Err(error) = engine.mark_done() {
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!("exec workflow: the finished state was not saved: {error}"),
                    });
                }
            }

            let mut completed = 0usize;
            let mut failed = 0usize;
            for state in engine.state().step_states.values() {
                match state {
                    crate::data::workflow_state::StepState::Succeeded
                    | crate::data::workflow_state::StepState::Skipped => completed += 1,
                    crate::data::workflow_state::StepState::Failed { .. } => failed += 1,
                    _ => {}
                }
            }
            (result, (completed, failed), engine)
        };

        // 9. PTY inactive — flush queued messages.
        frontend.set_pty_active(false);
        frontend.replay_queued();

        // 10. Determine whether the workflow ended with an error.
        // A Pause reached from the step-failure control board leaves a step in
        // `Failed`, so the step tally counts too — otherwise the worktree prompt
        // would greet a broken run with "completed successfully" (WI-0115 §1).
        // Every recovery action clears the failed status, so a run that recovered
        // and finished is not caught by this.
        let had_error = step_counts.1 > 0
            || matches!(
                engine_result,
                Err(_)
                    | Ok(WorkflowOutcome::Failed { .. })
                    | Ok(WorkflowOutcome::Aborted)
                    | Ok(WorkflowOutcome::Cancelled)
                    | Ok(WorkflowOutcome::CompletedTeardownFailed)
            );

        // 11. Report summary.
        //
        // `exit_code` is the unambiguous overall outcome:
        //   Some(0) — workflow completed successfully
        //   Some(N) — a step failed (Failed → failing step's exit code;
        //             Aborted → 1, since the user/engine bailed after a failure)
        //   None    — workflow paused; no terminal status yet
        //
        // Callers (CLI, TUI, API queue worker) inspect this to determine the
        // final success/failure of the run.
        let exit_code = match &engine_result {
            Ok(WorkflowOutcome::Completed) => Some(0),
            Ok(WorkflowOutcome::CompletedTeardownFailed) => Some(1),
            Ok(WorkflowOutcome::Failed { exit_code, .. }) => Some(*exit_code),
            Ok(WorkflowOutcome::Aborted) => Some(1),
            // SIGINT convention, as `CommandError::Aborted` maps to.
            Ok(WorkflowOutcome::Cancelled) => {
                Some(crate::data::command_status::CANCELLED_EXIT_CODE)
            }
            Ok(WorkflowOutcome::Paused) => None,
            Err(_) => Some(1),
        };
        frontend.with(|frontend| {
            frontend.report_workflow_summary(&WorkflowSummary {
                steps_completed: step_counts.0,
                steps_failed: step_counts.1.max(if had_error { 1 } else { 0 }),
            })
        });

        // A named project whose run failed or was cancelled before any container
        // owned the checkouts: remove only what this attempt added and left
        // unused. There is then nothing to merge or publish. A paused run keeps
        // its checkouts for the resume.
        let mut cleaned_up = false;
        if let Some(prelaunch) = prelaunch {
            let paused = matches!(engine_result, Ok(WorkflowOutcome::Paused));
            if had_error && !paused && !prelaunch.is_launched() && prelaunch.has_created() {
                let report = frontend.with(|frontend| prelaunch.cleanup(frontend));
                engine.publication_checkouts_retained(
                    &report
                        .retained()
                        .map(|entry| entry.path.display().to_string())
                        .collect::<Vec<_>>(),
                )?;
                cleaned_up = true;
            } else {
                prelaunch.transfer();
            }
        }

        // 12. Worktree finalize. Automatic merge/push/PR is the primary
        // repository's only. Explicit publication keeps the checkout for retry.
        let mut repository_finalization =
            crate::command::commands::worktree_lifecycle::ProjectFinalizeOutcome::default();
        let paused = matches!(engine_result, Ok(WorkflowOutcome::Paused));
        if let Some(set) = project_worktrees
            .as_ref()
            .filter(|_| !cleaned_up && !paused)
        {
            let retained = frontend.with(|frontend| {
                set.finalize_secondaries_retaining(
                    &engine
                        .state()
                        .publication_bindings
                        .values()
                        .copied()
                        .collect::<Vec<_>>(),
                    frontend,
                )
            });
            engine.publication_checkouts_retained(
                &retained
                    .retained
                    .iter()
                    .map(|c| c.path.display().to_string())
                    .collect::<Vec<_>>(),
            )?;
            repository_finalization = retained;
        }
        if let Some(lifecycle) = worktree_lifecycle
            .as_ref()
            .filter(|_| !cleaned_up && !paused)
        {
            let result = match frontend
                .finalize_worktree(lifecycle, had_error, finalize_policy)
                .await
            {
                Ok(FinalizeOutcome::Done) => Ok(()),
                Ok(FinalizeOutcome::MergeFixRequested(failure)) => {
                    // The frontend lock is released here: the agent reports
                    // through the same frontend (see `finalize_worktree`).
                    // A named project's plan mounts the run worktrees, not the
                    // parent checkout holding the merge, so no merge-fix agent is
                    // launched there: the worktree is kept for the user.
                    // Say so instead of silently ignoring the accepted repair
                    // (behaviour review F18).
                    if project_plan.is_some() {
                        frontend.with(|frontend| {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Warning,
                            text: format!(
                                "the merge-fix agent is not available in a project; resolve the conflict in the kept worktree {} and merge it yourself",
                                lifecycle.worktree_path().display()
                            ),
                        });
                    });
                    }
                    let agent_ran = project_plan.is_none()
                        && run_merge_fix_agent(
                            &mut engine,
                            flags,
                            merge_fix_invoker.as_ref(),
                            &failure,
                            merge_fix_work_item.as_ref(),
                            &frontend,
                        )
                        .await;
                    frontend
                        .complete_merge_after_fix(lifecycle, &failure, agent_ran, finalize_policy)
                        .await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                frontend.with(|frontend| {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: worktree finalize failed: {e}"),
                    })
                });
                return Err(e);
            }
            frontend.replay_queued();
        }

        if let Some(plan) = &project_plan {
            // Observe the primary after its own lifecycle, including a kept merge
            // conflict. Each secondary's result remains independent.
            if let Some(set) = &project_worktrees {
                repository_finalization
                    .retained
                    .extend(frontend.with(|f| set.retained_checkouts(paused || cleaned_up, f)));
            }
            let bindings: Vec<_> = plan
                .pin()
                .bindings
                .iter()
                .map(|b| (b.id, b.slug.to_string(), b.id == plan.pin().primary))
                .collect();
            let kept = repository_finalization
                .retained
                .iter()
                .filter(|c| c.slug != plan.pin().primary_binding().slug.as_str())
                .count();
            for mut line in crate::command::project::publication::repository_summary(
                &bindings,
                &engine.state().publications,
                &repository_finalization.retained,
                &repository_finalization.removed,
            ) {
                if line.is_primary {
                    if let Some(result) = worktree_lifecycle
                        .as_ref()
                        .and_then(|l| l.finalization_summary())
                    {
                        let location = worktree_path
                            .as_ref()
                            .filter(|p| p.exists())
                            .map(|p| format!("; retained at {}", p.display()))
                            .unwrap_or_default();
                        line.text = format!("Repository {}: {result}{location}", line.slug);
                    }
                }
                frontend.write_message(UserMessage {
                    level: line.level,
                    text: line.text,
                });
            }
            let origin = engine
                .state()
                .work_item_source_id
                .as_ref()
                .map(|id| format!("; work item {id}"))
                .unwrap_or_default();
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "exec workflow: {}; kept {kept} secondary checkout(s){origin}",
                    match exit_code {
                        None => "paused",
                        Some(0) => "completed",
                        _ => "failed",
                    }
                ),
            });
        }

        // 13. Surface engine errors after lifecycle cleanup.
        if let Err(e) = engine_result {
            let err = CommandError::from(e);
            frontend.with(|frontend| {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("exec workflow: workflow engine error: {err}"),
                })
            });
            return Err(err);
        }

        Ok(ExecWorkflowOutcome {
            leader_verdict: None,
            prerequisites: None,
            workflow: workflow_path.display().to_string(),
            exit_code,
            worktree_used: worktree_path.is_some(),
        })
    }
}

/// The merge-fix agent's rendered prompt for `failure`.
///
/// The template is `worktree.mergeFix.promptTemplate` (a path relative to
/// the git root) when configured, else the built-in
/// [`MERGE_FIX_PROMPT_MD`]. A configured file that cannot be read is an
/// error: silently falling back would run an agent with instructions the
/// user did not choose.
pub(crate) fn merge_fix_prompt(
    config: &EffectiveConfig,
    failure: &MergeFailure,
    work_item: Option<&WorkItemContext>,
) -> Result<crate::data::workflow_prompt_template::Substitution, CommandError> {
    let template = match config.worktree_merge_fix_prompt_template() {
        Some(relative) => {
            let path = failure.git_root.join(&relative);
            crate::data::fs::repo_file::read_template(
                &failure.git_root,
                std::path::Path::new(&relative),
            )
            .map_err(|e| {
                CommandError::Other(format!(
                    "reading worktree.mergeFix.promptTemplate {}: {e}",
                    path.display()
                ))
            })?
        }
        None => MERGE_FIX_PROMPT_MD.to_string(),
    };
    Ok(render_merge_fix_prompt(
        &template,
        &MergeFixPromptVars {
            merge_command: &failure.command,
            merge_exit_code: failure.exit_code,
            merge_output: &failure.output,
            branch: &failure.branch,
            target_branch: &failure.target_branch,
            unmerged_paths: &failure.unmerged_paths,
        },
        work_item,
    ))
}

/// The agent and model the merge-fix agent runs: `--agent`/`--model` when
/// given, else the workflow's last step's, else the session's configured
/// agent.
pub(crate) fn merge_fix_agent(
    flags: &ExecWorkflowCommandFlags,
    last_step_agent: Option<AgentName>,
    last_step_model: Option<String>,
    session: &Session,
) -> Result<(AgentName, Option<String>), CommandError> {
    let agent = match &flags.agent {
        Some(name) => AgentName::new(name.as_str()).map_err(CommandError::from)?,
        None => match last_step_agent.or_else(|| session.default_agent().cloned()) {
            Some(agent) => agent,
            None => {
                return Err(CommandError::Other(
                    "no agent to run the merge fix with; pass --agent".to_string(),
                ))
            }
        },
    };
    let model = flags.model.clone().or(last_step_model);
    Ok((agent, model))
}

/// Run the merge-fix agent for a failed worktree merge-back and wait for it.
/// Returns whether the agent ran; a failure to start it is reported and the
/// caller falls back to keeping the worktree.
///
/// The agent runs in a container through the same launch path as an
/// `on_failure` remediation agent (`WorkflowEngine::run_remediation_agent`),
/// never on the host. Its session is re-rooted at the parent checkout's git
/// root, where the merge is in progress — the normal mount scope.
async fn run_merge_fix_agent(
    engine: &mut WorkflowEngine,
    flags: &ExecWorkflowCommandFlags,
    invoker: Option<&Session>,
    failure: &MergeFailure,
    work_item: Option<&WorkItemContext>,
    frontend: &SharedWorkflowFrontend,
) -> bool {
    let warn = |text: String| {
        frontend.with(|frontend| {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            })
        })
    };
    let Some(invoker) = invoker else {
        warn("merge-fix: no invoking session to mount the checkout with".to_string());
        return false;
    };
    let mut session = match Session::open_worktree_for(
        failure.git_root.clone(),
        failure.git_root.clone(),
        invoker,
    ) {
        Ok(session) => session,
        Err(e) => {
            warn(format!(
                "merge-fix: opening a session at {}: {e}",
                failure.git_root.display()
            ));
            return false;
        }
    };
    session.set_flags(workflow_flag_config(flags));
    if let Err(e) = session.add_overrides(workflow_flag_overrides(flags)) {
        warn(format!("merge-fix: {e}"));
        return false;
    }

    let prompt = match merge_fix_prompt(&session.effective_config(), failure, work_item) {
        Ok(prompt) => prompt,
        Err(e) => {
            warn(format!("merge-fix: {e}"));
            return false;
        }
    };
    for warning in prompt.warnings {
        warn(format!("merge-fix: {warning}"));
    }
    let (agent, model) = match merge_fix_agent(
        flags,
        engine.last_step_agent(),
        engine.last_step_model(),
        &session,
    ) {
        Ok(resolved) => resolved,
        Err(e) => {
            warn(format!("merge-fix: {e}"));
            return false;
        }
    };

    frontend.with(|frontend| {
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!(
                "launching {} to fix the merge of '{}' in {}",
                agent.as_str(),
                failure.branch,
                failure.git_root.display()
            ),
        })
    });
    let spec = RemediationAgentSpec {
        label: format!("merge-fix: {}", failure.branch),
        prompt: prompt.rendered,
        agent,
        model,
        extra_overlays: None,
        command_mounts: Vec::new(),
        // Merge-fix runs only outside named projects (the primary checkout).
        repo: None,
        repos: None,
    };
    // Same PTY bracketing as the engine run: messages queue while the
    // agent owns the terminal and replay once it exits.
    frontend.set_pty_active(true);
    let result = engine.run_remediation_agent(&session, spec).await;
    frontend.set_pty_active(false);
    frontend.replay_queued();
    // The stop failure itself was shown; the merge is not retried beside an
    // agent that may still be changing the checkout.
    if engine.agent_not_stopped() {
        return false;
    }
    match result {
        Ok(exit_code) => {
            tracing::info!(exit_code, "merge-fix agent exited");
            true
        }
        Err(e @ crate::engine::workflow::RemediationAgentError::Launch(_)) => {
            warn(format!("merge-fix: {e}"));
            false
        }
        // The agent started; whatever it changed is verified as usual.
        Err(e @ crate::engine::workflow::RemediationAgentError::Execution(_)) => {
            warn(format!("merge-fix: {e}"));
            true
        }
    }
}

/// Settings the workflow flags still carry that are config keys now
/// (`agents.launchMode`, `workflows.maxConcurrentSteps`), as `--set`-layer
/// overrides.
pub(crate) fn workflow_flag_overrides(
    flags: &ExecWorkflowCommandFlags,
) -> crate::data::config::ConfigOverrides {
    let mut pairs = Vec::new();
    if let Some(mode) = flags.launch_mode {
        pairs.push((
            "agents.launchMode".to_string(),
            serde_json::to_value(mode).expect("launch mode serializes"),
        ));
    }
    if let Some(n) = flags.max_concurrent {
        pairs.push((
            "workflows.maxConcurrentSteps".to_string(),
            serde_json::Value::from(n),
        ));
    }
    crate::data::config::ConfigOverrides::new(pairs)
}

/// The invoking session's effective config with the workflow flags applied.
pub(crate) fn workflow_effective_config(
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
) -> Result<crate::data::config::EffectiveConfig, crate::data::error::DataError> {
    let current = session.effective_config();
    let mut layers = current.layers().clone();
    layers.set.0.extend(workflow_flag_overrides(flags).0);
    crate::data::config::EffectiveConfig::resolve(
        layers,
        workflow_flag_config(flags),
        current.env().clone(),
    )
}

pub(crate) fn workflow_flag_config(
    flags: &ExecWorkflowCommandFlags,
) -> crate::data::config::FlagConfig {
    crate::data::config::FlagConfig {
        agent: flags.agent.clone(),
        model: flags.model.clone(),
        yolo: Some(flags.yolo),
        auto: Some(flags.auto),
        headless: Some(flags.non_interactive),
        overlays_raw: (!flags.overlay.is_empty()).then_some(flags.overlay.clone()),
        work_item: flags.work_item.clone(),
        leader: flags.leader.clone(),
        ..Default::default()
    }
}

/// Warn when `agent` is a deprecated vendor name; returns whether it warned.
pub(crate) fn emit_deprecation_warning(agent: &str, sink: &mut dyn UserMessageSink) -> bool {
    let Ok(agent) = crate::data::session::AgentName::new(agent) else {
        return false;
    };
    match crate::command::commands::launch_policy::LaunchPolicy::deprecation_warning(&agent) {
        Some(note) => {
            sink.write_message(note);
            true
        }
        None => false,
    }
}

/// Remove every `checkout_create_branch` setup step from `workflow`, emitting
/// a Warning for each one removed. Called only when the run executes inside an
/// isolated worktree — the worktree already put the run on its own branch, so
/// creating/checking out another branch there is redundant (and would move the
/// worktree off the branch the post-workflow merge dialog operates on).
pub(crate) fn skip_checkout_branch_steps_in_worktree(
    workflow: &mut Workflow,
    sink: &mut dyn UserMessageSink,
) {
    use crate::data::workflow_definition::SetupStep;
    workflow.setup.retain(|entry| match &entry.step {
        SetupStep::CheckoutCreateBranch { branch, .. } => {
            sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "skipping checkout_create_branch setup step (branch '{branch}'): \
                     the workflow is already running on an isolated worktree branch"
                ),
            });
            false
        }
        _ => true,
    });
}

/// Emit a Warning for each setup/teardown entry that names `context(workflow)`
/// in its overlay list. Workflow step progression state is not available
/// during those phases, so the dynamic prompt fields will be empty.
pub(crate) fn warn_context_workflow_in_phase(workflow: &Workflow, sink: &mut dyn UserMessageSink) {
    fn mentions_context_workflow(overlay: &str) -> bool {
        let t = overlay.trim();
        t.starts_with("context(workflow") && t[..t.len().min(20)].contains("workflow")
    }
    for (i, entry) in workflow.setup.iter().enumerate() {
        if let Some(overlays) = &entry.overlays {
            for o in overlays {
                if mentions_context_workflow(o) {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "setup step {i}: '{o}': context(workflow) in setup steps has \
                             no workflow step progress to surface yet; the dynamic prompt \
                             will reflect a setup phase only."
                        ),
                    });
                }
            }
        }
    }
    for (i, entry) in workflow.teardown.iter().enumerate() {
        if let Some(overlays) = &entry.overlays {
            for o in overlays {
                if mentions_context_workflow(o) {
                    sink.write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "teardown step {i}: '{o}': context(workflow) in teardown steps \
                             runs after the main workflow has finished; the dynamic prompt \
                             may not reflect live step progression."
                        ),
                    });
                }
            }
        }
    }
}

/// The merge-back policy for this run: flag > repo config > global config.
/// `None` means "ask", which the frontend answers from its headless profile
/// when nobody is attached.
pub(crate) fn finalize_policy(
    flags: &ExecWorkflowCommandFlags,
    session: &Session,
) -> FinalizePolicy {
    let config = session.effective_config();
    FinalizePolicy {
        on_dirty_merge_target: flags
            .on_dirty_merge_target
            .or_else(|| config.worktree_on_dirty_merge_target()),
        on_merge_failure: flags
            .on_merge_failure
            .or_else(|| config.worktree_merge_fix_on_failure()),
    }
}

/// Resolve the base image tag for setup/teardown containers.
/// Checks effective config, falls back to the project image tag convention.
pub(crate) fn resolve_base_image(session: &Session, git_root: &std::path::Path) -> String {
    if let Some(configured) = session.effective_config().base_image() {
        return configured;
    }
    if session.project().is_some() {
        // Named projects: the pinned setup root names the image family.
        return session.project_image_tag();
    }
    crate::data::image_tags::project_image_tag(git_root)
}

pub(crate) fn resolve_phase_image(
    session: &Session,
    git_root: &std::path::Path,
    acquisition: crate::engine::agent_runtime::ImageAcquisition,
) -> String {
    if acquisition == crate::engine::agent_runtime::ImageAcquisition::Import
        && session.effective_config().base_image().is_none()
    {
        // The project image is a build input under an importing runtime.
        // Its agent image contains that base and is the cached runnable image.
        let agent = session
            .effective_config()
            .agent()
            .unwrap_or_else(|| "claude".into());
        if session.project().is_some() {
            return session.agent_image_tag(&agent);
        }
        return crate::data::image_tags::agent_image_tag(git_root, &agent);
    }
    resolve_base_image(session, git_root)
}

/// Collect overlay specs and env vars for a single setup or teardown entry.
///
/// Merges the entry's own overlays with the global / repo / `AWMAN_OVERLAYS`
/// / `--overlay` flag sources, then resolves directories via the overlay
/// engine and captures env vars from the host process environment.
///
/// One call per entry — that's the whole point post-WI-0082: each step's
/// container sees only the entry's own overlays plus the standing sources,
/// not the union of all phase entries' overlays.
#[derive(Default)]
pub(crate) struct PhaseEnvironment {
    pub(super) exclusion_launch: Option<PhaseExclusionLaunch>,
    /// `env()` overlay values (and the run's fixed identity), passed by name.
    pub(super) env: std::collections::HashMap<String, String>,
    pub(super) secret_env: Vec<(String, crate::data::secret::SecretString)>,
    /// awman's own non-secret prerequisite-grant settings (`GIT_CONFIG_*`,
    /// `GIT_DIR`, `GH_REPO`, ...). They reach the container as `KEY=VALUE`
    /// literals: passing them by name would set them in the runtime CLI's
    /// own environment, which the caller-env deny-list refuses for
    /// `GIT_CONFIG_*`. Set only through [`Self::add_grant_literals`].
    pub(super) literal_env: std::collections::HashMap<String, String>,
}

pub(super) struct PhaseExclusionLaunch {
    pub collected: crate::data::config::overlays::CollectedOverlays,
    pub command_mounts: Vec<crate::engine::overlay::DirectorySpec>,
}

impl std::ops::Deref for PhaseEnvironment {
    type Target = std::collections::HashMap<String, String>;
    fn deref(&self) -> &Self::Target {
        &self.env
    }
}
impl std::ops::DerefMut for PhaseEnvironment {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.env
    }
}

impl PhaseEnvironment {
    /// Add a step's prerequisite grant env (its secrets travel separately,
    /// by name, through the container factory).
    ///
    /// - The run's fixed identity is passed by name, like an agent
    ///   container's `grant_env`, so its values are registered for output
    ///   redaction.
    /// - awman's own Git/gh settings are container literals, never
    ///   name-passed overrides (security.md, "Workflow prerequisite grants").
    pub(super) fn add_grant(
        &mut self,
        grant: &crate::engine::overlay::prerequisite_grants::GrantOverlays,
    ) {
        for (name, value) in &grant.identity_env {
            self.env.insert(name.clone(), value.clone());
        }
        self.add_grant_literals(&grant.env_literals);
    }

    /// Add a grant's non-secret settings as container literals. They win
    /// over an `env()` value or command secret of the same name, so nothing
    /// a user or workflow supplies replaces the settings that isolate a
    /// step's Git transport.
    pub(super) fn add_grant_literals<'a>(
        &mut self,
        literals: impl IntoIterator<Item = &'a (String, String)>,
    ) {
        for (name, value) in literals {
            self.env.remove(name);
            self.secret_env.retain(|(secret, _)| secret != name);
            self.literal_env.insert(name.clone(), value.clone());
        }
    }

    fn resolve(
        names: &[String],
        secrets: Option<&crate::data::secret::CommandSecrets>,
        host: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let mut env = Self::default();
        for name in names {
            if let Some(value) = secrets.and_then(|s| s.get(name)) {
                env.secret_env.push((name.clone(), value.clone()));
            } else if let Some(value) = host(name) {
                env.env.insert(name.clone(), value);
            }
        }
        env
    }
}

pub(crate) fn collect_single_entry_overlays(
    engines: &Engines,
    session: &Session,
    cli_typed: &[TypedOverlay],
    caller_source: crate::data::config::overlays::OverlaySource,
    command_mounts: &[crate::engine::overlay::DirectorySpec],
    entry_overlays: Option<&[String]>,
    image_tag: Option<&str>,
) -> Result<
    (
        Vec<crate::engine::container::options::OverlaySpec>,
        PhaseEnvironment,
    ),
    CommandError,
> {
    let invoker = engines.agent_engine.workspace_overlay_session(session);
    let collected =
        invoker.collected_overlays_from(cli_typed.to_vec(), caller_source, None, entry_overlays)?;
    if !engines
        .agent_engine
        .workspace_exclusion_session(session)
        .workspace_exclusion_declarations()
        .map_err(crate::data::error::DataError::from)?
        .is_empty()
    {
        // Resolve the actual selected phase roots before scanning directories.
        let mut env = PhaseEnvironment::resolve(
            &collected.env_passthrough,
            engines.command_secrets().as_deref(),
            crate::data::config::env::host_var,
        );
        env.exclusion_launch = Some(PhaseExclusionLaunch {
            collected,
            command_mounts: command_mounts.to_vec(),
        });
        return Ok((Vec::new(), env));
    }

    // Prefer the running image's baked-in $HOME (the actual runtime
    // authority) over what the local Dockerfile.dev says — the two can
    // diverge when the Dockerfile was changed but the image hasn't been
    // rebuilt yet, in which case mounting at the Dockerfile-derived path
    // silently breaks credential passthrough.
    let container_home = match (image_tag, engines.container_runtime.as_ref()) {
        (Some(tag), Some(rt)) => rt.image_home_dir(tag)?,
        _ => None,
    };
    let request = crate::engine::overlay::PhaseOverlayRequest {
        directories: collected.directories,
        ssh_directories: collected.ssh_directories,
        container_home,
    };
    let overlay_specs = engines
        .overlay_engine
        .build_scoped_overlays(session, request, None, command_mounts)
        .map_err(|e| {
            CommandError::Other(format!(
                "failed to resolve overlays for setup/teardown container: {e}",
            ))
        })?;

    let command_secrets = engines.command_secrets();
    let env = PhaseEnvironment::resolve(
        &collected.env_passthrough,
        command_secrets.as_deref(),
        crate::data::config::env::host_var,
    );

    Ok((overlay_specs, env))
}

/// Pre-resolve overlay specs and env vars for every entry in a setup or
/// teardown phase.
///
/// Each entry is resolved independently via [`collect_single_entry_overlays`]
/// (per-step overlay isolation, WI-0082). Git protection is derived by the
/// phase runtime from its authorized workspace at the actual guest path.
///
/// Returns one `Result` per entry. The caller decides error policy:
/// - **Setup** aborts the entire phase on the first `Err`.
/// - **Teardown** passes errors through to the factory; `run_teardown`
///   handles per-step failures gracefully.
pub(crate) type PhaseOverlayResult = Result<
    (
        Vec<crate::engine::container::options::OverlaySpec>,
        PhaseEnvironment,
    ),
    CommandError,
>;

pub(crate) fn resolve_phase_overlays(
    engines: &Engines,
    session: &Session,
    cli_typed: &[TypedOverlay],
    command_mounts: &[crate::engine::overlay::DirectorySpec],
    entries: &[Option<Vec<String>>],
    caller_source: crate::data::config::overlays::OverlaySource,
    image_tag: &str,
) -> Vec<PhaseOverlayResult> {
    entries
        .iter()
        .map(|entry| {
            let (overlays, env) = collect_single_entry_overlays(
                engines,
                session,
                cli_typed,
                caller_source,
                command_mounts,
                entry.as_deref(),
                Some(image_tag),
            )?;
            Ok((overlays, env))
        })
        .collect()
}

/// Recovery never dispatches setup, main, a leader, or remediation. It uses
/// the inputs saved before the original run and the existing phase statuses.
pub(crate) async fn finish_cancelled_cleanup(
    engines: &Engines,
    original_session: &Session,
    mut cleanup: crate::data::workflow_cleanup::WorkflowCleanup,
    frontend: SharedWorkflowFrontend,
) -> Result<(), CommandError> {
    let mut launch_engines = engines.clone();
    launch_engines.agent_engine = Arc::new(
        (*engines.agent_engine)
            .clone()
            .with_workspace_exclusion_session(original_session.clone()),
    );
    let engines = &launch_engines;
    // Private execution input is recreated after a restart, since the
    // original temp file was owned by the cancelled invocation.
    let recovery_input = cleanup
        .work_item_context
        .as_ref()
        .filter(|context| {
            original_session.project().is_some() || context.key.starts_with("remote-")
        })
        .map(|context| {
            crate::command::work_item::restore_work_item_input(context, original_session)
        })
        .transpose()?;
    // Older cleanup records saved the private input alongside user overlays.
    // Remove that stale source; the newly staged file is a command mount.
    let recovery_command_mounts: Vec<_> = recovery_input
        .as_ref()
        .and_then(|input| {
            cleanup.cli_overlays.retain(|overlay| {
                !matches!(overlay,
                    TypedOverlay::Directory(directory)
                        if directory.container == input.container_path.to_string_lossy())
            });
            input.overlay.as_ref()
        })
        .and_then(|overlay| match overlay {
            TypedOverlay::Directory(directory) => Some(directory.clone()),
            _ => None,
        })
        .into_iter()
        .collect();
    // A named-project run resumes its cleanup with the binding map it ran
    // with. A Default record can never be finished from a named session (or
    // the reverse): the mounts would not be the ones the run used.
    let project_plan = match (&cleanup.project_plan, original_session.project_membership()) {
        (None, None) => None,
        (Some(persisted), Some(_)) => {
            let plan = crate::data::project::ResolvedProjectWorkspace::from_persisted(persisted)
                .map_err(|e| CommandError::ProjectUnavailable {
                    name: "workflow cleanup".into(),
                    code: ProjectErrorCode::ProjectWorkspaceInvalid,
                    reason: e.to_string(),
                })?;
            if original_session.project() != Some(plan.pin()) {
                return Err(CommandError::ProjectPlanMissing);
            }
            crate::command::project::launch_plan::reverify_launch_plan(
                &plan,
                engines.runtime.as_ref(),
                &engines.git_engine,
            )?;
            Some(Arc::new(plan))
        }
        _ => return Err(CommandError::ProjectPlanMissing),
    };
    let session = Session::open_worktree_for(
        cleanup.workdir.clone(),
        cleanup.workdir.clone(),
        original_session,
    )?;
    // Cleanup obeys each entry's saved `repo`/`repos` scope.
    let teardown_scopes = super::phase_container::PhaseRepoScope::teardown(&cleanup.workflow);
    let steps: Vec<_> = cleanup
        .workflow
        .teardown
        .iter()
        .map(|e| e.step.clone())
        .collect();
    let aborts: Vec<_> = cleanup
        .workflow
        .teardown
        .iter()
        .map(|e| e.abort_on_failure)
        .collect();
    let entries: Vec<_> = cleanup
        .workflow
        .teardown
        .iter()
        .map(|e| e.overlays.clone())
        .collect();
    let project_identity = match &project_plan {
        Some(plan) => {
            let root = cleanup.state_root.as_deref().unwrap_or(&cleanup.workdir);
            let saved = crate::data::workflow_state_store::WorkflowStateStore::at_git_root(root)
                .load_for_key(
                    cleanup.work_item_context.as_ref().map(|c| c.key.as_str()),
                    &crate::engine::workflow::workflow_name_for(&cleanup.workflow),
                )?
                .and_then(|state| state.project_run)
                .ok_or_else(|| {
                    CommandError::Other(
                        "saved project admission is missing; cannot resume cancellation cleanup"
                            .into(),
                    )
                })?;
            let contexts = ProjectRun::context_identities(original_session, engines)?;
            let current = super::resume_project::snapshot(
                plan,
                &contexts,
                engines,
                plan.pin().setup_root.path(),
                &saved.images.keys().cloned().collect::<Vec<_>>(),
                &cleanup.workflow,
            )?;
            current.validate_saved(&saved)?;
            Some(current)
        }
        None => None,
    };
    let mut engine = WorkflowEngine::resume(
        &session,
        crate::engine::workflow::WorkflowSpec::new(cleanup.workflow)
            .with_project_run(project_identity)
            .with_work_item_context(cleanup.work_item_context.or_else(|| {
                cleanup
                    .work_item
                    .map(|(number, content)| WorkItemContext::from_legacy(number, content))
            }))
            .with_state_root(cleanup.state_root),
        crate::engine::workflow::WorkflowEngineDeps {
            frontend: frontend.clone().into_workflow_frontend(),
            agent_factory: Box::new(CleanupOnlyFactory),
        },
    )
    .await?;
    engine.cancel_run().await?;
    if !engine.state().teardown_completed && !steps.is_empty() {
        // Saved tuples never authorize mounts; the phase boundary re-derives protection.
        let resolved = resolve_phase_overlays(
            engines,
            &session,
            &cleanup.cli_overlays,
            &recovery_command_mounts,
            &entries,
            crate::data::config::overlays::OverlaySource::Unknown,
            &cleanup.image,
        );
        let runtime = engines.require_container_runtime()?;
        tokio::task::block_in_place(|| {
            engine.resume_teardown_cancelled(&steps, &aborts, |step| {
                let (overlays, env) = resolved[step.index]
                    .as_ref()
                    .map_err(|e| EngineError::Other(e.to_string()))?;
                super::phase_container::PhaseContainerFactory {
                    engine: engines.runtime.as_ref(),
                    runtime,
                    frontend: &frontend,
                    agent_engine: &engines.agent_engine,
                    session: &session,
                    image: &cleanup.image,
                    workdir: &cleanup.mount_path,
                    interactive: false,
                    secret_env: &[],
                    transport: None,
                    git_cache_seed: None,
                    project: project_plan.as_ref().map(|plan| {
                        super::phase_container::PhaseProject {
                            plan,
                            scopes: &teardown_scopes,
                            read_only: false,
                        }
                    }),
                    // Cancel recovery runs on checkouts a previous run used.
                    launched: &Default::default(),
                }
                .build(step, env, overlays)
            })
        })?;
    }
    engine.mark_done()?;
    if let Some(plan) = &project_plan {
        report_cancelled_checkouts(engines, plan, &frontend);
    }
    Ok(())
}

/// Cancellation never publishes or removes a repository's checkout; list
/// every run checkout it kept so the work can be found and reviewed.
fn report_cancelled_checkouts(
    engines: &Engines,
    plan: &crate::data::project::ResolvedProjectWorkspace,
    frontend: &SharedWorkflowFrontend,
) {
    let mut kept = 0usize;
    for repo in plan.repos().iter().chain(plan.omitted()) {
        if repo.host_path == repo.original_root || !repo.host_path.exists() {
            continue;
        }
        kept += 1;
        let git = &engines.git_engine;
        let branch = plan
            .checkouts()
            .iter()
            .find(|checkout| checkout.binding == repo.binding)
            .map(|checkout| checkout.branch.clone())
            .or_else(|| git.current_branch(&repo.host_path))
            .unwrap_or_else(|| "detached HEAD".into());
        report_cancelled_checkout(
            git,
            &repo.slug.to_string(),
            &repo.host_path,
            &branch,
            &mut **frontend.lock().unwrap(),
        );
    }
    if kept > 0 {
        frontend.lock().unwrap().write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!("cancellation kept {kept} checkout(s); review them before removing"),
        });
    }
}

/// The state says nothing about repositories inside, so name those first.
fn report_cancelled_checkout<S: UserMessageSink + ?Sized>(
    git: &crate::engine::git::GitEngine,
    slug: &str,
    path: &std::path::Path,
    branch: &str,
    sink: &mut S,
) {
    if let Ok(nested) = git.nested_repositories(path) {
        nested.report(sink);
    }
    let state = match git.is_clean(path) {
        Ok(true) => "no uncommitted changes",
        Ok(false) => "uncommitted changes",
        Err(_) => "state unknown",
    };
    sink.write_message(UserMessage {
        level: MessageLevel::Warning,
        text: format!(
            "Repository {slug}: cancelled; retained at {} (branch {branch}; {state}); not merged, pushed or published",
            path.display()
        ),
    });
}

struct CleanupOnlyFactory;
#[async_trait::async_trait]
impl crate::engine::workflow::factory::AgentExecutionFactory for CleanupOnlyFactory {
    async fn execution_for_step(
        &self,
        _: &WorkflowStep,
        _: &Session,
        _: &crate::engine::workflow::factory::WorkflowRuntimeContext,
    ) -> Result<crate::engine::agent_runtime::execution::AgentExecution, EngineError> {
        Err(EngineError::Other(
            "cancel recovery cannot launch agents".into(),
        ))
    }
    fn inject_prompt(
        &self,
        _: &crate::engine::agent_runtime::execution::AgentExecution,
        _: &str,
    ) -> Result<Option<()>, EngineError> {
        Ok(None)
    }
    async fn stop_agent(
        &self,
        _: &crate::data::session::AgentHandle,
        _: Option<crate::engine::agent_runtime::execution::CancelHandle>,
    ) -> Result<(), EngineError> {
        // It launches nothing, so it has nothing to stop.
        Ok(())
    }
}

#[cfg(test)]
mod cancelled_checkout_tests {
    use super::*;
    use awman_test_support::{fixtures::RepoBuilder, TestCase, TestSandbox};

    #[test]
    fn a_cancelled_checkout_names_the_submodule_that_was_not_checked() {
        #[cfg(windows)]
        crate::engine::git::transport::install_windows_spawn(awman_host_shims::spawn_git);
        let s = TestSandbox::for_test(TestCase::component(
            "command::commands::exec_workflow::prepare::cancelled_checkout_tests::a_cancelled_checkout_names_the_submodule_that_was_not_checked",
        ));
        let env: std::collections::BTreeMap<_, _> = (s.env().iter())
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        let git = crate::engine::git::GitEngine::with_env(
            crate::data::config::env::EnvSnapshot::from_full_env(env),
        );
        let repo = RepoBuilder::new(&s, "web").file("a", "a").init();
        let sub = RepoBuilder::at(&s, repo.path().join("sub"))
            .file("f", "f")
            .init();
        repo.commit("record sub");
        sub.write("f", "edited inside");
        let mut sink = crate::data::message::RecordingMessageSink::new();
        report_cancelled_checkout(&git, "web", repo.path(), "main", &mut sink);
        let texts: Vec<_> = sink.all().into_iter().map(|m| m.text).collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[0].starts_with("sub: awman did not check inside"));
        assert!(texts[1].contains("(branch main; no uncommitted changes)"));
    }
}

#[cfg(test)]
mod command_secrets_tests {
    use super::*;
    use crate::data::secret::{CommandSecrets, SecretString};

    #[test]
    fn phase_env_uses_requested_caller_values_before_host_without_literal_secrets() {
        let secrets = CommandSecrets::new([
            ("TOKEN".into(), SecretString::new("test-secret-phase")),
            (
                "PRIVATE".into(),
                SecretString::new("test-secret-unrequested"),
            ),
        ])
        .unwrap();
        let env = PhaseEnvironment::resolve(
            &["TOKEN".into(), "HOST_ONLY".into()],
            Some(&secrets),
            |_| Some("host-value".into()),
        );
        assert_eq!(env.secret_env.len(), 1);
        assert_eq!(env.secret_env[0].0, "TOKEN");
        assert_eq!(env.secret_env[0].1.expose(), "test-secret-phase");
        assert!(!env.env.contains_key("TOKEN"));
        assert!(!env.env.contains_key("PRIVATE"));
        assert_eq!(env.env["HOST_ONLY"], "host-value");
    }

    /// A teardown `push_branch` with a token grant: awman's Git settings
    /// reach the step container as literals, so its options pass the
    /// caller-env deny-list that refused them when they were name-passed.
    #[test]
    fn push_grant_settings_are_container_literals_and_the_token_stays_name_passed() {
        use crate::engine::container::{
            options::ResolvedContainerOptions, phase_step::PhaseStepContainerSpec,
        };
        let mut grant = crate::engine::overlay::prerequisite_grants::GrantOverlays::none();
        grant.identity_env = vec![("GIT_AUTHOR_NAME".into(), "Run".into())];
        grant.env_literals = [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_SYSTEM", "/dev/null"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "credential.helper"),
            ("GIT_CONFIG_VALUE_0", ""),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_DIR", "/meta/isolated"),
            ("GIT_WORK_TREE", "/work"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let token = crate::engine::auth::credential::SecretString::new("test-secret-grant");
        grant.secret_env = vec![("AWMAN_GIT_TOKEN".into(), token.clone())];

        let mut env = PhaseEnvironment::default();
        // A user `env()` value or command secret of a grant name is replaced.
        env.env.insert("GIT_DIR".into(), "/user/value".into());
        env.secret_env
            .push(("GIT_WORK_TREE".into(), SecretString::new("test-secret-x")));
        env.add_grant(&grant);
        assert!(
            env.env.keys().all(|k| k == "GIT_AUTHOR_NAME"),
            "{:?}",
            env.env
        );
        assert!(env.secret_env.is_empty());
        assert_eq!(env.literal_env["GIT_CONFIG_GLOBAL"], "/dev/null");
        assert_eq!(env.literal_env["GIT_DIR"], "/meta/isolated");

        // The workflow file's own step env cannot replace them.
        let step_env = std::collections::HashMap::from([(
            "GIT_CONFIG_GLOBAL".to_string(),
            "/workflow/value".to_string(),
        )]);
        let spec = PhaseStepContainerSpec {
            host_access: false,
            private_git: None,
            builtin_launch: None,
            image: "fixture",
            workdir: std::path::Path::new("/work"),
            overlays: &[],
            env: &env.env,
            literal_env: &env.literal_env,
            command: "true",
            step_env: Some(&step_env),
        };
        let mut resolved = ResolvedContainerOptions::resolve(spec.options()).unwrap();
        // As `ContainerRuntime::start_project_background` adds grant secrets.
        resolved
            .env_overrides
            .extend(grant.secret_env.iter().cloned());
        resolved.validate_caller_env().unwrap();
        let literals: Vec<_> = resolved
            .env_literal
            .iter()
            .filter(|l| l.key == "GIT_CONFIG_GLOBAL")
            .map(|l| l.value.as_str())
            .collect();
        assert_eq!(literals, ["/dev/null"]);
        assert_eq!(resolved.env_literal.len(), grant.env_literals.len());
        let mut names: Vec<_> = resolved
            .env_overrides
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        names.sort();
        assert_eq!(names, ["AWMAN_GIT_TOKEN", "GIT_AUTHOR_NAME"]);
        assert!(!format!("{:?}", spec.options()).contains("test-secret-grant"));
    }
}
