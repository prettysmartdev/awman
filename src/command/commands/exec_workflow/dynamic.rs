//! Dynamic workflows (WI-0092, WI-0115 §2): discovering a previous run,
//! offering to resume it, driving the leader agent, and its control board.
//!
//! Split out of `commands/exec_workflow.rs` by WI 0114 F-51. A child module
//! of `exec_workflow`, so it reaches that module's private items unchanged.

use super::execute::{ReviewedWorktrees, RunWorktrees};
use super::*;
use crate::command::commands::worktree_lifecycle::ProjectWorktreePlan;
use crate::command::project::worktree_guard::LaunchMarker;
use crate::data::program_status::EffectiveStatus;
use crate::engine::workflow::program_status::{
    countdown_duration, describe_status, is_completion_response, reported_failure_reason,
    respond_to_report, tracker_working_epoch, CompletionArm, ReportAdmission, ReportedResponse,
};

// ─── Dynamic-workflow resume (WI-0115 §2) ────────────────────────────────────

/// A previous `--dynamic` run recovered from disk: the workflow its leader
/// designed, and the engine state that run left behind.
#[derive(Debug)]
pub(crate) struct PreviousDynamicRun {
    pub(crate) workflow: Workflow,
    /// The saved `dynamic-NNNN.toml` the workflow was parsed from.
    pub(crate) workflow_path: PathBuf,
    pub(crate) state: crate::data::workflow_state::WorkflowState,
}

/// Why [`discover_previous_dynamic_run`] found no resumable run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DynamicDiscoveryMiss {
    /// There is simply no previous run recorded here. Ordinary and silent —
    /// a worktree kept after a clean run looks exactly like this, and telling
    /// the user a completed run "cannot be resumed" would be noise.
    NothingToResume,
    /// A previous run left something behind, but it cannot be reconstructed.
    /// The string says what is missing, phrased for the user.
    Unusable(String),
    IdentityMismatch(String),
}

/// Look for a resumable dynamic run inside a worktree or remote clone.
///
/// A run is resumable only as a pair — the leader's `workflow.toml` and the
/// engine state that references it. Neither half present is
/// [`DynamicDiscoveryMiss::NothingToResume`]; one half present without the
/// other is [`DynamicDiscoveryMiss::Unusable`], which is worth interrupting the
/// user over because it means a run *was* there and something ate half of it.
pub(crate) fn discover_previous_dynamic_run(
    state_git_root: &Path,
    work_item: &WorkItemContext,
) -> Result<PreviousDynamicRun, DynamicDiscoveryMiss> {
    use crate::data::fs::WorkflowDirs;
    use crate::data::workflow_state_store::WorkflowStateStore;
    use DynamicDiscoveryMiss::{NothingToResume, Unusable};

    let workflow_path = WorkflowDirs::dynamic_workflow_path_for_key(state_git_root, &work_item.key)
        .map_err(|e| Unusable(e.to_string()))?;
    if !workflow_path.exists() {
        // A run that finished cleanly deletes its saved workflow but keeps its
        // (all-succeeded) state file, so a kept worktree lands here routinely.
        // Only a state file with work still left in it means something is
        // genuinely missing.
        return Err(
            match unresumed_dynamic_state_exists(state_git_root, &work_item.key) {
                true => Unusable(format!(
                    "no saved workflow.toml at {} — the previous run's generated workflow is gone",
                    workflow_path.display()
                )),
                false => NothingToResume,
            },
        );
    }
    let raw = std::fs::read_to_string(&workflow_path)
        .map_err(|e| Unusable(format!("reading {}: {e}", workflow_path.display())))?;
    let workflow = Workflow::parse(&raw, crate::data::workflow_definition::WorkflowFormat::Toml)
        .map_err(|e| Unusable(format!("the saved workflow.toml no longer parses: {e}")))?;

    let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
    let store = WorkflowStateStore::at_git_root(state_git_root.to_path_buf());
    let state = match store.load_for_key(Some(&work_item.key), &workflow_name) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Err(Unusable(format!(
                "no saved workflow state for '{workflow_name}' at {} — there is no progress to \
                 resume from",
                store
                    .state_path_for_key(Some(&work_item.key), &workflow_name)
                    .map_err(|e| Unusable(e.to_string()))?
                    .display()
            )));
        }
        Err(e) => return Err(Unusable(format!("reading the saved workflow state: {e}"))),
    };

    work_item
        .validate_saved_identity(&state)
        .map_err(|e| DynamicDiscoveryMiss::IdentityMismatch(e.to_string()))?;
    Ok(PreviousDynamicRun {
        workflow,
        workflow_path,
        state,
    })
}

/// Does `state_git_root` hold a dynamic workflow state for `work_item` that
/// still has steps left to run?
///
/// Used to tell "the previous run finished and tidied up after itself" apart
/// from "the previous run's generated workflow went missing". The state file is
/// named after the workflow title, which is exactly what the missing
/// `workflow.toml` would have told us — so this scans the workflows directory
/// for the work item's state file rather than guessing the title.
pub(crate) fn unresumed_dynamic_state_exists(state_git_root: &Path, key: &str) -> bool {
    let dir = crate::data::fs::WorkflowDirs::repo_dir_for(state_git_root);
    let marker = format!("-{key}-");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json")
            || !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(&marker))
        {
            return false;
        }
        match crate::data::workflow_state_store::WorkflowStateStore::read_state_path(&path) {
            // A state whose every step succeeded or was skipped has nothing
            // left to resume, so its workflow.toml is not missed. Note this
            // deliberately is not `is_complete()`: a failed or aborted run is
            // "complete" by that predicate — every step terminal — and it is
            // exactly the run whose missing workflow the user needs told about.
            Ok(Some(state)) => {
                completed_step_count(&state) < state.step_states.len()
                    || state.needs_publication_retry()
            }
            _ => false,
        }
    })
}

/// What [`ExecWorkflowCommand::offer_dynamic_resume`] decided.
pub(crate) enum DynamicResumeOutcome {
    /// Resume the previous run from the chosen step; no leader runs.
    /// Boxed because the plan is far larger than the other two variants.
    Resume(Box<DynamicResumePlan>),
    /// Design a new workflow with a fresh leader pass. `abandoned` is a
    /// previous run the user chose not to resume; the caller discards it once
    /// the run is admitted and owns its checkout.
    Fresh {
        abandoned: Option<AbandonedDynamicRun>,
    },
    /// The user cancelled the command; nothing was created or deleted.
    Cancelled,
}

impl DynamicResumeOutcome {
    fn fresh() -> Self {
        Self::Fresh { abandoned: None }
    }
}

/// A saved dynamic run the user answered "start fresh" for. Discarding it is a
/// side effect, so it waits until the fresh run is admitted.
pub(crate) struct AbandonedDynamicRun {
    state_root: PathBuf,
    key: String,
    workflow_name: String,
    workflow_path: PathBuf,
}

impl AbandonedDynamicRun {
    /// Clear both halves so neither this run's state check nor the next
    /// invocation trips over the abandoned run. A state file that cannot be
    /// deleted is a warning, not a failure.
    pub(crate) fn discard(self, frontend: &mut dyn ExecWorkflowCommandFrontend) {
        let store =
            crate::data::workflow_state_store::WorkflowStateStore::at_git_root(self.state_root);
        if let Err(e) = store.delete_for_key(Some(&self.key), &self.workflow_name) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("exec workflow: failed to delete stale workflow state: {e}"),
            });
        }
        let _ = std::fs::remove_file(&self.workflow_path);
    }
}

/// A resume the user confirmed: which saved workflow to run, and from where.
pub(crate) struct DynamicResumePlan {
    workflow: Workflow,
    workflow_path: PathBuf,
    state: crate::data::workflow_state::WorkflowState,
    /// Validated step graph of the saved workflow.
    dag: crate::data::workflow_dag::WorkflowDag,
    /// The step the user chose to start from.
    start_step: Option<String>,
    /// Root the rewritten state must be written back to.
    state_root: PathBuf,
}

/// Everything [`ExecWorkflowCommand::execute_generated_workflow`] needs. Both
/// dynamic paths — leader-designed and resumed — fill one in.
pub(crate) struct DynamicExecution {
    invocation_id: Option<uuid::Uuid>,
    workflow: Workflow,
    workflow_path: PathBuf,
    work_item_context: WorkItemContext,
    work_item_overlay: Option<TypedOverlay>,
    git_root_for_scope: PathBuf,
    cwd: PathBuf,
    base_session: Session,
    mount_path: PathBuf,
    worktree_path: Option<PathBuf>,
    lifecycle: Option<WorktreeLifecycle>,
    worktree_git_mount: Option<crate::data::git_layout::ProtectedGitMounts>,
    skip_state_resume_prompt: bool,
    /// Granted before the leader started (assume-all); narrowed to the
    /// generated workflow in `execute_generated_workflow`.
    prerequisites: Box<crate::command::commands::workflow_prerequisites::PreparedPrerequisites>,
    frontend: SharedWorkflowFrontend,
    /// Named projects: the invocation plan the leader already ran with.
    project: Option<ProjectRun>,
}

/// Copy the leader's generated `workflow.toml` to its stable per-work-item path
/// inside the run checkout. Best-effort: a failure costs a later resume, never the
/// run in progress.
pub(crate) fn save_dynamic_workflow_copy(
    state_git_root: &Path,
    work_item: &WorkItemContext,
    generated_path: &Path,
) {
    let Ok(dest) = crate::data::fs::WorkflowDirs::dynamic_workflow_path_for_key(
        state_git_root,
        &work_item.key,
    ) else {
        return;
    };
    let result = dest
        .parent()
        .map(std::fs::create_dir_all)
        .unwrap_or(Ok(()))
        .and_then(|()| std::fs::copy(generated_path, &dest).map(|_| ()));
    if let Err(e) = result {
        tracing::warn!(
            dest = %dest.display(),
            error = %e,
            "failed to save the dynamic workflow copy; this run will not be resumable"
        );
    }
}

/// Retire both halves of a resumable dynamic run — the saved `workflow.toml`
/// and the engine state that references it (WI-0115 §2b).
///
/// Called when a dynamic run finishes with exit code 0, from both the
/// leader-designed and the resumed path. Best-effort: a worktree the user kept
/// is only tidier for this, and failing to delete it must not fail the run.
/// Both must go together — a state file with no workflow beside it is what
/// produces a spurious "cannot be resumed" notice on the next invocation.
pub(crate) fn clear_dynamic_resume_artifacts(
    state_git_root: &Path,
    work_item: &WorkItemContext,
    workflow_name: &str,
) {
    if let Ok(path) =
        crate::data::fs::WorkflowDirs::dynamic_workflow_path_for_key(state_git_root, &work_item.key)
    {
        let _ = std::fs::remove_file(path);
    }
    let store = crate::data::workflow_state_store::WorkflowStateStore::at_git_root(
        state_git_root.to_path_buf(),
    );
    if let Err(e) = store.delete_for_key(Some(&work_item.key), workflow_name) {
        tracing::warn!(
            work_item = %work_item.key,
            workflow = %workflow_name,
            error = %e,
            "failed to delete the finished dynamic run's workflow state"
        );
    }
}

/// Outcome of driving a single leader/repair agent attempt through the stuck →
/// yolo countdown → auto-advance pipeline.
#[derive(Debug, PartialEq)]
pub(crate) enum LeaderDriveOutcome {
    /// The leader countdown advanced; proceed to validation.
    Advanced,
    /// A viewer explicitly advanced from the control board.
    AdvancedByUser,
    /// The startup grace expired before the leader emitted output.
    StartupExpired,
    /// The leader container exited on its own with this code; proceed to
    /// validation unless it failed before producing the workflow.
    Exited(i32),
    /// A failed exit with a descriptor-recognised authentication error.
    AuthRejected(crate::engine::auth::credential::CredentialFingerprint),
    /// The user aborted the dynamic invocation.
    Aborted,
    /// The user paused at the leader step — stop cleanly (no error) and leave
    /// the worktree in place so re-running resumes with a fresh leader.
    Paused,
    /// The user asked (via the Workflow Control Board) to restart the leader
    /// agent from scratch. The caller relaunches a fresh leader with the
    /// original prompt.
    Restart,
    /// An external cancel request stopped the leader container.
    Cancelled,
    /// The leader reported a problem over OSC 7501 (WI 0141) and either its
    /// `AgentBlocked`/`AgentError` countdown expired or it exited without
    /// recovering. Never an advance; the string is the agent's reason.
    Failed(String),
}

enum LeaderPlanResult {
    Generated {
        workflow: Box<Workflow>,
        agents: Vec<crate::command::commands::workflow_admission::WorkflowAgent>,
        verdict: Option<crate::data::leader_verdict::LeaderVerdict>,
    },
    Finished(ExecWorkflowOutcome),
}

/// The leader a fresh dynamic run launches, and what it is shown.
struct LeaderSelection {
    dynamic: crate::data::config::ResolvedDynamicWorkflows,
    /// Where the leader was configured: the leader's own refusals and
    /// failures name it.
    origin: crate::command::commands::workflow_preflight::LeaderOrigin,
    /// The leader as admission admits it: what its launch's policy is
    /// resolved for.
    admitted: crate::command::commands::workflow_admission::WorkflowAgent,
    model: Option<String>,
    agents_section: String,
}

struct DynamicPreflight {
    plan: crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan,
    leader: LeaderSelection,
    /// Every agent offered to the leader (the leader excluded), admitted
    /// with it once the run is known to start fresh (not resume), whatever
    /// form the work item reference took.
    offered: Vec<crate::command::commands::workflow_admission::WorkflowAgent>,
}

/// What every leader attempt of one dynamic run launches with. Only the
/// prompt and the role label (`leader`, `repair N`) change between attempts.
/// A run's leader launch, prepared once ([`ExecWorkflowCommand::prepare_leader`]).
pub(crate) struct PreparedLeader {
    /// Run options without the attempt's prompt.
    options: AgentRunOptions,
    policy: crate::data::agent_policy::ResolvedAgentPolicy,
    /// The definition the leader was admitted with (WI 0142): every attempt
    /// builds from it.
    definition: crate::engine::agent::ResolvedAgent,
}

pub(crate) struct LeaderLaunch<'a> {
    /// The run's admission; the leader's policy is resolved against it.
    admission: &'a crate::command::commands::workflow_admission::WorkflowAdmission<'a>,
    /// The worktree session the leader runs in.
    session: &'a Session,
    /// The leader as admission admitted it.
    admitted: &'a crate::command::commands::workflow_admission::WorkflowAgent,
    agent: &'a crate::data::session::AgentName,
    model: Option<&'a str>,
    /// The original repository root, which names a Default run's image.
    image_git_root: &'a Path,
    context_overlays: Vec<crate::engine::overlay::ContextOverlay>,
    system_prompt: Option<String>,
    work_item_overlay: Option<&'a TypedOverlay>,
    /// The run's fixed commit identity, as every step gets it.
    grant_env: Vec<(String, String)>,
    project_plan: Option<&'a Arc<crate::data::project::ResolvedProjectWorkspace>>,
    worktree_git_mount: Option<&'a crate::data::git_layout::ProtectedGitMounts>,
    launched: &'a LaunchMarker,
    extra_mounts: Vec<crate::engine::overlay::DirectorySpec>,
    ssh_directories: Vec<crate::engine::overlay::DirectorySpec>,
}

impl ExecWorkflowCommand {
    async fn fresh_dynamic_preflight(
        &self,
        flags: &ExecWorkflowCommandFlags,
        access: crate::data::workspace::WorkspaceAccess,
        frontend: &mut SharedWorkflowFrontend,
    ) -> Result<DynamicPreflight, CommandError> {
        let paths = crate::data::RepoDockerfilePaths::new(
            crate::engine::image_prep::image_setup_root(&self.session).path(),
        );
        let dynamic = resolve_dynamic_workflows(&self.session, flags)?;
        let choice = resolve_leader_model(flags, &self.session, &dynamic)?;
        // Check project setup before the unified review can prepare images
        // or acquire credentials. Diagnostic mode only reports prerequisites.
        if !flags.prerequisites.check_only {
            validate_dynamic_agent_dockerfiles(&self.session, &dynamic, &choice)?;
        }
        let leader_agent = choice.agent.clone();
        // A pending leader is listed by name only. Its definition is
        // resolved by admission after the explicit approval below.
        let pending = matches!(
            crate::command::commands::agent_trust::check_agent_trust(&self.session, &leader_agent)
                .map_err(|e| choice.origin.attribute(e))?,
            crate::command::commands::agent_trust::TrustCheck::Pending(_)
        );
        // Discovery reads the recipe folder and every definition: on the
        // blocking pool.
        let (available, warnings) = {
            let (engine, session) = (Arc::clone(&self.engines.agent_engine), self.session.clone());
            let leader = leader_agent.clone();
            crate::command::launch::off_executor(move || {
                let mut files = paths.discover_agent_dockerfiles();
                let deferred = files
                    .iter()
                    .position(|(name, _)| pending && name == leader.as_str())
                    .map(|index| files.remove(index));
                let (mut available, warnings) = engine.filter_available_agents(&session, files);
                available.extend(deferred);
                Ok((available, warnings))
            })
            .await?
        };
        for text in warnings {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            });
        }
        let crate::command::commands::workflow_preflight::OfferedAgents {
            section: agents_section,
            agents,
            warnings,
            ..
        } = agents_section_for_leader(&dynamic, &available)?;
        for text in warnings {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            });
        }
        // The leader and every agent it may choose, for the admission a fresh
        // run makes before the leader runs (`run_dynamic`). The generated
        // workflow is admitted again inside the repair loop.
        let leader = crate::command::commands::workflow_admission::WorkflowAgent::named(
            "leader",
            leader_agent.clone(),
            access,
            choice.model.is_some(),
            None,
        );
        let mut offered = Vec::new();
        // The leader may give any offered agent a model.
        for name in agents.iter().filter(|a| *a != leader_agent.as_str()) {
            offered.push(
                crate::command::commands::workflow_admission::WorkflowAgent::named(
                    format!("agent '{name}' offered to the leader"),
                    crate::data::session::AgentName::new(name)?,
                    access,
                    true,
                    self.settings_profile.clone(),
                ),
            );
        }
        let preflight =
            crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::dynamic(
                agents,
                Some(&choice),
                &self.session,
                flags,
            )?;
        Ok(DynamicPreflight {
            plan: preflight,
            leader: LeaderSelection {
                dynamic,
                origin: choice.origin,
                admitted: leader,
                model: choice.model,
                agents_section,
            },
            offered,
        })
    }

    /// Dynamic mode (WI-0092): a leader agent designs a `workflow.toml` for the
    /// requested work item, then awman validates and executes it. Performs all
    /// shared setup (worktree, context, work item) exactly once, then falls
    /// through to [`execute_prepared`] — it never re-enters
    /// `run_with_frontend`.
    pub(crate) async fn run_dynamic(
        self,
        frontend: Box<dyn ExecWorkflowCommandFrontend>,
        discovery: crate::command::work_item::WorkItemDiscovery,
    ) -> Result<ExecWorkflowOutcome, CommandError> {
        let mut frontend = SharedWorkflowFrontend::new(frontend);

        // ── Effective (implied) flags: --dynamic forces --yolo, --worktree,
        //    and context(workflow) (WI-0092 §4). Computed once so all
        //    downstream code sees the correct values.
        let mut effective_flags = self.flags.clone();
        apply_dynamic_implied_flags(&mut effective_flags);

        let base_session = self.session.clone();
        // The command's access (a read-only lease engine narrows it) and the
        // one admission every workflow of this run is admitted against: the
        // leader and its offered agents, a resumed workflow, and each
        // generated workflow inside the repair loop.
        let admission = self.admission(&effective_flags, self.access())?;
        // Validated before any question, and only when worktrees are created
        // (a remote session clones instead and names no checkout).
        let naming_policy = if base_session.session_type().is_remote() {
            None
        } else {
            Some(
                self.session
                    .effective_config()
                    .worktree_naming_policy()
                    .map_err(|e| CommandError::Other(e.to_string()))?,
            )
        };
        // The leader and the agents offered to it have no access field.
        let access = admission.access().agent();
        let git_root_for_scope = base_session.git_root().to_path_buf();
        // An ambiguous item needs a complete summary before its choice.
        // A unique item can inspect saved state first and use the resume scope.
        let (fresh, (work_item, reviewed)) = if matches!(
            discovery,
            crate::command::work_item::WorkItemDiscovery::Ambiguous { .. }
        ) {
            let fresh = self
                .fresh_dynamic_preflight(&effective_flags, access, &mut frontend)
                .await?;
            let review = frontend.with(|f| self.review_work_item(&fresh.plan, discovery, f))?;
            (Some(fresh), review)
        } else {
            let frozen = frontend.with(|f| self.freeze_work_item(discovery, f))?;
            (None, (frozen, None))
        };
        let frozen = work_item.ok_or(crate::command::work_item::WorkItemError::MissingInput)?;
        let item = &frozen.item;
        let cwd = base_session.working_dir().to_path_buf();
        // What the resume question and the saved state are keyed on. The
        // input itself is staged only once the run is admitted (and never
        // under `--check-prerequisites`), as a static run stages it.
        let work_item_context =
            crate::command::work_item::frozen_work_item_context(&frozen, &base_session)?;
        let wi_key = item.key.clone();

        frontend.with(|frontend| LaunchPolicy::for_session(&self.session).warn_config(frontend));

        // ── Worktree prepare BEFORE launching the leader (WI-0092 §5). ──────
        let remote_clone = base_session.session_type().is_remote();
        // Named projects (WI 0045 §12.2): every writable Git binding gets its
        // own worktree; a plain-directory binding is refused before any is
        // created. `--dynamic` implies a writable `--worktree` run.
        let plan_access = admission.access().plan();
        // Decided, not owned: planning names every checkout (and refuses a
        // writable plain-directory binding) without side effects. The run
        // lease is taken only after admission, below.
        let worktree_name = super::super::checkout_naming::CheckoutNameInputs::workflow(
            Some(item),
            Path::new("dynamic"),
            naming_policy.unwrap_or_default(),
        );
        let mut project_worktree_plan =
            self.plan_project_worktrees(!remote_clone, &worktree_name, plan_access)?;
        if remote_clone && !self.flags.prerequisites.check_only {
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: "Skipping worktree creation for remote session — repo is already isolated."
                    .into(),
            });
        }
        let mut default_lifecycle = self.default_lifecycle(!remote_clone, &worktree_name)?;
        let primary = project_worktree_plan
            .as_ref()
            .and_then(ProjectWorktreePlan::primary)
            .or(default_lifecycle.as_ref());

        // ── Resumable previous run? (WI-0115 §2) ────────────────────────────
        //
        // Decided from the saved state before admission, because a resume
        // admits the saved workflow and a fresh run its leader. Nothing is
        // created, locked or deleted here: an abandoned run is discarded only
        // once the run is admitted and owns its checkout.
        //
        // A dynamic run stashes its generated workflow.toml beside the engine's
        // state file inside its own worktree or remote clone. Both survive a
        // Ctrl-C abort and both die with that checkout.
        let resume_root = primary
            .map(|lifecycle| lifecycle.worktree_path())
            .unwrap_or(&git_root_for_scope);
        let offer_resume = match primary.filter(|_| !self.flags.prerequisites.check_only) {
            Some(lifecycle) => frontend.with(|frontend| {
                lifecycle.should_offer_resume(frontend, self.flags.on_existing_worktree)
            })?,
            None => !self.flags.prerequisites.check_only,
        };
        let (resume_plan, abandoned) = if !offer_resume {
            (None, None)
        } else {
            match frontend.with(|frontend| {
                self.offer_dynamic_resume(resume_root, &work_item_context, frontend)
            })? {
                DynamicResumeOutcome::Resume(plan) => (Some(plan), None),
                DynamicResumeOutcome::Fresh { abandoned } => (None, abandoned),
                DynamicResumeOutcome::Cancelled => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!(
                            "exec workflow: cancelled; the previous dynamic run for work item \
                         {wi_key} is unchanged."
                        ),
                    });
                    return Ok(ExecWorkflowOutcome {
                        leader_verdict: None,
                        prerequisites: None,
                        workflow: format!("dynamic-{wi_key}"),
                        exit_code: None,
                        worktree_used: false,
                    });
                }
            }
        };

        // Scope is fixed before preparation: a resume has a concrete workflow;
        // a fresh dynamic run includes the leader and every agent offered to it.
        // Agent Dockerfiles come from the selected setup source (the primary
        // repository, or the project folder in project-owned mode).

        let paths = crate::data::RepoDockerfilePaths::new(
            crate::engine::image_prep::image_setup_root(&base_session).path(),
        );
        // Every agent this run may launch, deduplicated: the project plan
        // covers each of them.
        let (mut preflight, leader_plan) = if let Some(plan) = &resume_plan {
            let launched = admission.launched(&plan.workflow)?;
            validate_workflow_agent_dockerfiles(&launched, &paths)?;
            let preflight =
                crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::for_workflow(
                    &plan.workflow,
                    &launched,
                    &base_session,
                    admission.default_agent(),
                );
            (preflight, None)
        } else {
            let fresh = match fresh {
                Some(fresh) => fresh,
                None => {
                    self.fresh_dynamic_preflight(&effective_flags, access, &mut frontend)
                        .await?
                }
            };
            (fresh.plan, Some((fresh.leader, fresh.offered)))
        };
        let trust = self.workflow_trust_checks(&preflight)?;
        let admission_frontend = frontend.clone();
        let defer = !trust.is_empty();
        let admit = async {
            self.approve_workflow_agents(trust, &admission_frontend)?;
            if let Some(plan) = &resume_plan {
                let launched = admission.launched(&plan.workflow)?;
                let mut definitions = admission.launched_definitions(&launched).await?;
                let admitted = admission_frontend
                    .with(|f| admission.check(&plan.workflow, &launched, &mut definitions, f))?;
                admission.check_host_settings(&admitted).await?;
            } else if let Some((leader, offered)) = &leader_plan {
                // A fresh run: admit the leader and every agent it may choose
                // before the worktree, images or leader exist.
                let mut definitions = admission
                    .definitions(
                        std::iter::once(&leader.admitted)
                            .chain(offered)
                            .map(|agent| agent.agent.clone()),
                    )
                    .await?;
                admission_frontend.with(|f| {
                    admission.check_dynamic(
                        &leader.admitted,
                        offered,
                        &leader.origin,
                        &mut definitions,
                        f,
                    )
                })?;
                let mut admitted = vec![leader.admitted.clone()];
                admitted.extend(offered.iter().cloned());
                admission.check_host_settings(&admitted).await?;
            }
            Ok::<_, CommandError>(())
        };
        // C: the initial review, once, before the leader: every repository's
        // branch/worktree names when this interactive run creates checkouts
        // (WI 0172). The leader, generated steps, retries, setup/teardown and
        // failure agents all use the allocation accepted here.
        let mut naming = self.naming_draft(
            project_worktree_plan.as_ref(),
            default_lifecycle.as_ref(),
            &frontend,
        );
        let review = self.review_prerequisites(
            &preflight,
            Some(&frozen),
            reviewed,
            naming.as_mut(),
            format!("dynamic-{wi_key}"),
            &frontend,
        );
        let result = if defer {
            let result = review.await?;
            admit.await?;
            result
        } else {
            admit.await?;
            review.await?
        };
        let accepted = match result {
            PrerequisiteReview::Accepted(accepted) => *accepted,
            PrerequisiteReview::CheckOnly(outcome) => return Ok(outcome),
        };
        let leader_plan = leader_plan.map(|(leader, _)| leader);
        preflight.definitions = admission.admitted_definitions();
        self.apply_reviewed_names(
            naming.as_ref(),
            project_worktree_plan.as_mut(),
            default_lifecycle.as_mut(),
        )?;
        // Accepted: own the run, then clear a run the user chose not to resume.
        let project_worktrees = project_worktree_plan
            .map(ProjectWorktreePlan::lease)
            .transpose()?;
        if let Some(abandoned) = abandoned {
            frontend.with(|frontend| abandoned.discard(frontend));
        }
        let can_ask = accepted.can_ask;
        let mut prerequisites = self
            .remediate_prerequisites(&preflight, accepted, false, &frontend)
            .await?;
        // Admitted and running: stage the frozen work item, kept alive
        // through the leader, every step, teardown and cancellation.
        let prepared_input =
            crate::command::work_item::prepare_frozen_work_item_input(&frozen, &base_session)?;

        // The worktrees, and one immutable plan for the leader, its repairs,
        // every generated step, retry and remediation agent (§12.1). The
        // clone of a remote session has a real .git directory and no parent
        // checkout to merge into: no worktree, Git mount or finalization.
        let run = self
            .prepare_reviewed_worktrees(
                &mut frontend,
                ReviewedWorktrees {
                    default_lifecycle,
                    project_worktrees,
                    naming,
                    isolate: !remote_clone,
                    inputs: &worktree_name,
                },
                &mut prerequisites.report,
                resume_plan.is_some(),
                plan_access,
                &preflight.definitions,
            )
            .await?;
        self.check_aw_before_images(
            &preflight,
            &mut prerequisites,
            can_ask,
            false,
            &run,
            resume_plan.as_ref().map(|p| &p.workflow),
            &git_root_for_scope,
            &frontend,
        )
        .await?;
        let RunWorktrees {
            lifecycle,
            path: worktree_path,
            git_mount: worktree_git_mount,
            project: project_run,
        } = run;
        let run_root = worktree_path
            .clone()
            .unwrap_or_else(|| git_root_for_scope.clone());
        let launched = project_run
            .as_ref()
            .map(ProjectRun::launch_marker)
            .unwrap_or_default();
        let project_plan = project_run.as_ref().map(|run| Arc::clone(&run.plan));
        // Pin the linked-worktree metadata before the leader can edit `.git`.
        prerequisites.flow.set_worktree(worktree_path.clone());
        let mount_path = run_root.clone();
        let state_git_root = self.workflow_state_root_for(&run_root);

        let leader_session = if remote_clone {
            base_session.clone()
        } else {
            // Re-root at the worktree, carrying over the invoking session's
            // builtin block, default agent, env and global config.
            let leader_git_root = run_root.clone();
            Session::open_worktree_for(run_root.clone(), leader_git_root, &self.session)?
        };

        // ── Resume path: no leader, no context seeding, no image build for a
        //    leader that is never launched. Rewrite the saved state so the
        //    engine restarts at the chosen step and hand it straight to the
        //    shared execution tail (WI-0115 §2).
        if let Some(plan) = resume_plan {
            let DynamicResumePlan {
                workflow,
                workflow_path,
                mut state,
                dag,
                start_step,
                state_root,
            } = *plan;
            if let Some(start_step) = &start_step {
                state.rewind_to(&dag, start_step);
            }
            let store =
                crate::data::workflow_state_store::WorkflowStateStore::at_git_root(state_root);
            store.save(&state).map_err(|e| {
                CommandError::Other(format!("rewriting the resumed workflow state: {e}"))
            })?;
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "Resuming the previous dynamic workflow for work item {wi_key} \
                     from {}",
                    start_step
                        .as_ref()
                        .map(|s| format!("step '{s}'"))
                        .unwrap_or_else(|| "unfinished repository publication".into())
                ),
            });
            let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
            let outcome = self
                .execute_generated_workflow(
                    &admission,
                    DynamicExecution {
                        invocation_id: None,
                        workflow,
                        workflow_path,
                        work_item_context,
                        work_item_overlay: prepared_input.overlay.clone(),
                        git_root_for_scope,
                        cwd,
                        base_session,
                        mount_path,
                        worktree_path,
                        lifecycle,
                        worktree_git_mount,
                        // The resume prompt already asked; execute_prepared must
                        // not ask the same question in different words.
                        skip_state_resume_prompt: true,
                        prerequisites,
                        frontend,
                        project: project_run,
                    },
                )
                .await?;
            // A resumed run that finishes clean is as done as a fresh one.
            if outcome.exit_code == Some(0) {
                clear_dynamic_resume_artifacts(
                    &state_git_root,
                    &prepared_input.context,
                    &workflow_name,
                );
            }
            return Ok(outcome);
        }

        let LeaderSelection {
            dynamic,
            origin: _,
            admitted: leader_admitted,
            model: leader_model,
            agents_section,
        } = leader_plan.expect("fresh dynamic run has a prepared leader");
        let leader_agent = leader_admitted.agent.clone();

        let leader_work_item_path = &prepared_input.container_path;

        // ── Resolve the context(workflow) overlay for the leader. ───────────
        // Allocate the run identity before planning so the leader, repairs,
        // generated steps and later resumes all share the same scratch.
        let invocation_id = uuid::Uuid::new_v4();
        let _context_lease =
            crate::data::fs::context_dirs::ContextDirResolver::from_env(leader_session.env())?
                .workflow_lease(invocation_id)?;
        let leader_step_info = crate::engine::context_prompt::WorkflowStepInfo {
            workflow_title: format!("Dynamic workflow for {}", work_item_context.title),
            current_step_name: "Dynamic workflow planning (leader / repair)".into(),
            current_step_index: None,
            total_steps: 0,
            steps: Vec::new(),
            work_item_number: work_item_context.number,
            work_item_identifier: work_item_context.identifier.clone(),
            work_item_title: Some(work_item_context.title.clone()),
        };
        // The leader always gets context(workflow); in a named project it
        // also gets the configured project/repo contexts the steps will see.
        let mut leader_context_specs = vec![crate::command::commands::ContextOverlaySpec {
            key: None,
            scope: crate::data::config::overlays::ContextScope::Workflow,
            permission: crate::data::config::overlays::OverlayPermission::ReadWrite,
        }];
        if project_plan.is_some() {
            let configured = leader_session
                .collected_overlays(Vec::new(), None, None)?
                .context_overlays;
            leader_context_specs.extend(configured.into_iter().filter(|spec| {
                spec.scope != crate::data::config::overlays::ContextScope::Workflow
            }));
        }
        let context_definition = admission
            .admitted_definitions()
            .get(&leader_agent)
            .ok_or_else(|| CommandError::Other("dynamic leader was not admitted".into()))?;
        let leader_policy = LaunchPolicy::for_session(&leader_session)
            .with_git(&self.engines.git_engine)
            .with_definition(&context_definition);
        let leader_policy = match &project_plan {
            Some(plan) => leader_policy.with_workspace_access(plan.access()),
            None => leader_policy,
        };
        let leader_policy = match &project_run {
            Some(run) => leader_policy.with_context_identities(run.contexts.clone()),
            None => leader_policy,
        };
        let (leader_context_overlays, leader_system_prompt) = leader_policy
            .resolve_context_overlays(
                &leader_context_specs,
                &leader_agent,
                Some(invocation_id),
                Some(&leader_step_info),
                frontend.lock().unwrap().as_mut(),
            )?;
        let context_dir = leader_context_overlays
            .iter()
            .find(|o| matches!(o.scope, crate::engine::overlay::ContextScope::Workflow))
            .map(|o| o.host_path.clone())
            .ok_or_else(|| {
                CommandError::Other("failed to resolve workflow context directory".into())
            })?;

        frontend.report_workflow_context_path(&context_dir);

        // ── Seed the context dir: remove stale workflow.toml, write reference. ──
        let generated_path = context_dir.join("workflow.toml");
        let _ = std::fs::remove_file(&generated_path);
        std::fs::write(
            context_dir.join("workflow-usage.md"),
            crate::data::dynamic_workflow_assets::WORKFLOW_USAGE_MD,
        )
        .map_err(|e| CommandError::Other(format!("writing workflow-usage.md: {e}")))?;

        let session_max_concurrent_steps = admission.max_concurrent_steps();
        let guidance = dynamic.guidance_texts();
        let leader_prompt = crate::data::dynamic_workflow_assets::build_leader_prompt(
            &work_item_context.display_label(),
            &leader_work_item_path.display().to_string(),
            &agents_section,
            session_max_concurrent_steps,
            guidance.as_deref(),
        );
        let leader_prompt = crate::data::dynamic_workflow_assets::substitute_workflow_prerequisites(
            &leader_prompt,
            &prerequisites.report.leader_summary(),
        );

        // Record the run checkout's baseline so we can detect a leader that
        // illicitly modifies source files (WI-0092 §7 mutation guard).
        let run_baseline = self.engines.git_engine.checkout_fingerprint(&run_root)?;

        // ── Wrap the frontend so the agent run + yolo ticks can share it. ───
        let shared = frontend.clone();

        let leader = LeaderLaunch {
            admission: &admission,
            session: &leader_session,
            admitted: &leader_admitted,
            agent: &leader_agent,
            model: leader_model.as_deref(),
            image_git_root: &git_root_for_scope,
            context_overlays: leader_context_overlays,
            system_prompt: leader_system_prompt,
            work_item_overlay: prepared_input.overlay.as_ref(),
            grant_env: crate::engine::overlay::prerequisite_grants::agent_container_env(
                &prerequisites.grants,
            ),
            project_plan: project_plan.as_ref(),
            worktree_git_mount: worktree_git_mount.as_ref(),
            launched: &launched,
            extra_mounts: Vec::new(),
            ssh_directories: Vec::new(),
        };
        let retry = if frozen.item.is_inline() {
            "Restart the submitted command".into()
        } else {
            format!(
                "Re-run `awman exec workflow --dynamic --work-item {}`",
                frozen.select_ref
            )
        };
        let (validated_workflow, verdict) = match self
            .drive_leader_to_workflow(
                &leader,
                shared.clone(),
                &generated_path,
                leader_prompt,
                &wi_key,
                &retry,
                worktree_path.is_some(),
                Some((
                    &run_root,
                    &run_baseline,
                    if remote_clone {
                        "session clone"
                    } else {
                        "worktree"
                    },
                )),
                None,
            )
            .await?
        {
            LeaderPlanResult::Generated {
                workflow, verdict, ..
            } => (*workflow, verdict),
            LeaderPlanResult::Finished(outcome) => return Ok(outcome),
        };

        // Project setup failures are terminal, outside the leader's repair
        // budget. An unprepared agent cannot create its project Dockerfile under
        // the mutation guard or expand the reviewed prerequisite scope.
        validate_workflow_agent_dockerfiles(&admission.launched(&validated_workflow)?, &paths)?;

        // Stash the generated workflow inside the checkout so a failed run can
        // be resumed without a second leader-design pass (WI-0115 §2).
        save_dynamic_workflow_copy(&state_git_root, &work_item_context, &generated_path);

        // Captured before the workflow moves into the execution tail: the state
        // file is keyed by workflow name, and the cleanup below needs it.
        let dynamic_workflow_name = crate::engine::workflow::workflow_name_for(&validated_workflow);

        let mut outcome = self
            .execute_generated_workflow(
                &admission,
                DynamicExecution {
                    invocation_id: Some(invocation_id),
                    workflow: validated_workflow,
                    workflow_path: generated_path,
                    work_item_context,
                    work_item_overlay: prepared_input.overlay.clone(),
                    git_root_for_scope,
                    cwd,
                    base_session,
                    mount_path,
                    worktree_path,
                    lifecycle,
                    worktree_git_mount,
                    // Fresh versus resume was settled before launching the leader.
                    skip_state_resume_prompt: true,
                    prerequisites,
                    frontend: shared,
                    project: project_run,
                },
            )
            .await?;

        // A clean finish means there is nothing left to resume; drop *both*
        // halves so the next run on this work item starts from a fresh design.
        if outcome.exit_code == Some(0) {
            clear_dynamic_resume_artifacts(
                &state_git_root,
                &prepared_input.context,
                &dynamic_workflow_name,
            );
        }
        outcome.leader_verdict = verdict;
        Ok(outcome)
    }

    /// Run a caller-supplied dynamic prompt in its existing workspace. Its
    /// verdict can end the invocation before workflow prerequisites or
    /// isolated checkouts are prepared. On proceed, the very same frontend
    /// drives the admitted workflow through the normal execution tail.
    pub(super) async fn run_supplied_leader(
        mut self,
        inputs: LeaderInputs,
        frontend: SharedWorkflowFrontend,
        command_access: crate::data::workspace::WorkspaceAccess,
    ) -> Result<ExecWorkflowOutcome, CommandError> {
        let context_dir = self.durable_context_dir.as_ref().ok_or_else(|| {
            CommandError::Other("supplied leader requires a context directory".into())
        })?;
        std::fs::create_dir_all(context_dir)
            .map_err(|error| EngineError::io(context_dir, error))?;
        let usage = context_dir.join("workflow-usage.md");
        std::fs::write(
            &usage,
            crate::data::dynamic_workflow_assets::WORKFLOW_USAGE_MD,
        )
        .map_err(|error| EngineError::io(&usage, error))?;
        let generated_path = context_dir.join("workflow.toml");
        frontend.with(|f| f.report_workflow_context_path(context_dir));
        let trusted_source = self
            .session
            .is_git_repo()
            .then(|| {
                self.engines
                    .git_engine
                    .capture_workflow_git_source(self.session.git_root())
            })
            .transpose()?;

        let (workflow, agents, verdict) = {
            use crate::command::commands::workflow_admission::WorkflowAgent;
            let admission = self
                .admission(&self.flags, command_access)?
                .with_admitted_inputs(inputs.admitted_definitions, inputs.collected_overlays);
            let access = admission.access().agent();
            let agent = inputs.choice.agent.clone();
            let leader_admitted = WorkflowAgent::named(
                "leader",
                agent.clone(),
                access,
                inputs.choice.model.is_some(),
                None,
            );
            let offered = inputs
                .offered_agents
                .iter()
                .filter(|name| !name.eq_ignore_ascii_case(agent.as_str()))
                .map(|name| {
                    Ok(WorkflowAgent::named(
                        format!("agent '{name}' offered to the leader"),
                        crate::data::session::AgentName::new(name)?,
                        access,
                        true,
                        self.settings_profile.clone(),
                    ))
                })
                .collect::<Result<Vec<_>, CommandError>>()?;
            let preflight =
                crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::dynamic(
                    inputs.offered_agents,
                    Some(&inputs.choice),
                    &self.session,
                    &self.flags,
                )?;
            self.approve_workflow_agents(self.workflow_trust_checks(&preflight)?, &frontend)?;
            let mut definitions = admission
                .definitions(
                    std::iter::once(&leader_admitted)
                        .chain(&offered)
                        .map(|a| a.agent.clone()),
                )
                .await?;
            frontend.with(|f| {
                admission.check_dynamic(
                    &leader_admitted,
                    &offered,
                    &inputs.choice.origin,
                    &mut definitions,
                    f,
                )
            })?;
            let mut admitted = vec![leader_admitted.clone()];
            admitted.extend(offered);
            admission.check_host_settings(&admitted).await?;
            let launched = LaunchMarker::default();
            let leader = LeaderLaunch {
                admission: &admission,
                session: &self.session,
                admitted: &leader_admitted,
                agent: &agent,
                model: inputs.choice.model.as_deref(),
                image_git_root: &inputs.image_root,
                context_overlays: inputs.context_overlays,
                system_prompt: inputs.system_prompt,
                work_item_overlay: None,
                grant_env: Vec::new(),
                project_plan: inputs.project_plan.as_ref(),
                worktree_git_mount: None,
                launched: &launched,
                extra_mounts: inputs.leader_mounts,
                ssh_directories: inputs.ssh_directories,
            };
            match self
                .drive_leader_to_workflow(
                    &leader,
                    frontend.clone(),
                    &generated_path,
                    inputs.prompt,
                    &inputs.label,
                    "Restart the submitted command",
                    false,
                    None,
                    trusted_source.as_ref(),
                )
                .await?
            {
                LeaderPlanResult::Finished(outcome) => return Ok(outcome),
                LeaderPlanResult::Generated {
                    workflow,
                    agents,
                    verdict,
                } => {
                    let launched = admission.launched(&workflow)?;
                    validate_workflow_agent_dockerfiles(
                        &launched,
                        &crate::data::RepoDockerfilePaths::new(&inputs.image_root),
                    )?;
                    // A pinned run cannot expand its image generation.
                    if let Some(images) = self.session.lease_images() {
                        for agent in &agents {
                            if !images.agents.contains_key(agent.agent.as_str()) {
                                return Err(CommandError::Other(format!(
                                    "agent '{}' has no image pinned for this run",
                                    agent.agent.as_str()
                                )));
                            }
                        }
                    }
                    (*workflow, agents, verdict)
                }
            }
        };
        self.flags.workflow = Some(generated_path);
        self.prepared_image_agents = inputs.prepared_agents;
        self = self.with_caller_admission(CallerAdmission {
            workflow,
            agents,
            images_prepared: false,
        });
        let mut outcome = Box::pin(self.run_static(
            frontend,
            crate::command::work_item::WorkItemDiscovery::None,
            command_access,
            Some(uuid::Uuid::new_v4()),
        ))
        .await?;
        outcome.leader_verdict = verdict;
        Ok(outcome)
    }

    /// One leader and repair drive for both work-item and supplied-prompt runs.
    #[allow(clippy::too_many_arguments)] // The attempt loop shares one leader launch and its gate.
    async fn drive_leader_to_workflow(
        &self,
        leader: &LeaderLaunch<'_>,
        mut shared: SharedWorkflowFrontend,
        generated_path: &Path,
        leader_prompt: String,
        run_label: &str,
        retry: &str,
        worktree_used: bool,
        mutation_guard: Option<(&Path, &Vec<u8>, &str)>,
        trusted_source: Option<&crate::engine::git::remote_push::WorkflowGitSource>,
    ) -> Result<LeaderPlanResult, CommandError> {
        // ── Wire an engine request channel so Ctrl-W opens the Workflow
        //    Control Board during the leader phase (the leader runs without a
        //    `WorkflowEngine`, so nothing else installs a sender). Registering
        //    it here makes the shared `engine_tx_shared` slot the TUI reads
        //    non-empty; the leader select loops below drain the receiver. The
        //    real engine overwrites this sender once the generated workflow
        //    starts.
        let (engine_tx, mut engine_rx) = tokio::sync::mpsc::unbounded_channel::<EngineRequest>();
        shared.lock().unwrap().attach_engine(
            crate::engine::workflow::frontend::EngineHandles::requests(engine_tx),
        );

        // The leader and every repair use the same frontend and launch policy.
        // The generated workflow is admitted inside the repair loop, so the
        // leader gets every refusal back to correct.
        // The leader's definition as admission admitted it (WI 0142): its
        // policy and every attempt's build come from this one snapshot. A
        // leader admission did not record is resolved here, on the blocking
        // pool, and judged by the policy step below.
        let leader_definition = match leader.admission.admitted_definitions().get(leader.agent) {
            Some(definition) => definition,
            None => {
                self.engines
                    .agent_engine
                    .resolve_definition_off_executor(leader.session, leader.agent)
                    .await?
            }
        };
        let prepared_leader = self.prepare_leader(leader, &leader_definition, &shared)?;
        let mut repair = WorkflowRepairLoop::new(generated_path.to_path_buf(), leader_prompt);
        let verdict_redaction = crate::engine::auth::redaction::RedactionSet::new();
        let mut verdict = None;
        let mut auth_retried = false;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(LeaderPlanResult::Finished(self.cancelled_during_leader(
                    &shared,
                    run_label,
                    worktree_used,
                )));
            }
            let label = repair.label();
            let mut progress = crate::engine::workflow::actions::WorkflowStepProgressInfo {
                name: label.clone(),
                agent: leader.agent.as_str().to_owned(),
                model: leader.model.map(str::to_owned),
                has_step_override: true,
                status: crate::engine::workflow::actions::WorkflowStepStatus::Running,
                depends_on: Vec::new(),
                max_concurrent: Some(1),
            };
            shared.with(|f| f.report_workflow_progress(std::slice::from_ref(&progress)));
            let current_prompt = repair.prompt().to_string();
            // What this attempt starts from: nothing on the first, the
            // previous attempt's file on a repair.
            let before = std::fs::read(generated_path).ok();
            let drive = self
                .drive_leader_agent(
                    leader,
                    &prepared_leader,
                    shared.clone(),
                    &current_prompt,
                    &label,
                    &mut engine_rx,
                    &verdict_redaction,
                )
                .await?;
            if let Some(source) = trusted_source {
                self.engines
                    .git_engine
                    .ensure_workflow_git_source_unchanged(source)?;
            }
            if self.cancel.is_cancelled() {
                return Ok(LeaderPlanResult::Finished(self.cancelled_during_leader(
                    &shared,
                    run_label,
                    worktree_used,
                )));
            }
            match drive {
                LeaderDriveOutcome::AuthRejected(rejected) => {
                    // Never replay a repair, a verdict, or a partially written
                    // workflow. Only a replacement already obtained by the live
                    // monitor (or the operator) can justify restarting here.
                    let no_output = before.is_none()
                        && matches!(generated_path.try_exists(), Ok(false))
                        && self
                            .leader_verdict_gate
                            .as_ref()
                            .is_none_or(|gate| matches!(gate.verdict_file.try_exists(), Ok(false)));
                    if !auth_retried
                        && repair.is_first_attempt()
                        && no_output
                        && mutation_guard.is_none()
                    {
                        if let Some(monitor) = self.engines.credential_monitor.clone() {
                            let agent = leader.agent.clone();
                            let changed = crate::command::launch::off_executor(move || {
                                Ok(monitor.credential_state(&agent).is_ok_and(
                                    |(current, expiry)| {
                                        current != rejected
                                            && expiry.is_none_or(|time| {
                                                time > std::time::SystemTime::now()
                                            })
                                    },
                                ))
                            })
                            .await?;
                            if changed {
                                auth_retried = true;
                                shared.write_message(UserMessage {
                                    level: MessageLevel::Warning,
                                    text: "Leader authentication failed. Retrying once with the updated credential.".into(),
                                });
                                continue;
                            }
                        }
                    }
                    return Err(CommandError::DynamicLeaderFailed {
                        reason: crate::command::launch::credentials::auth_error(
                            leader.agent,
                            "leader credential rejected",
                        )
                        .to_string(),
                    });
                }
                LeaderDriveOutcome::StartupExpired if self.leader_verdict_gate.is_some() => {
                    return Err(CommandError::DynamicLeaderFailed {
                        reason: "leader startup grace expired before output".into(),
                    });
                }
                LeaderDriveOutcome::Advanced
                | LeaderDriveOutcome::AdvancedByUser
                | LeaderDriveOutcome::StartupExpired
                | LeaderDriveOutcome::Exited(0) => {}
                // A leader that failed without writing the workflow (bad
                // auth, a refused flag) is a leader failure, not a repair
                // attempt: re-validating the previous attempt's file would
                // only spend the repair budget.
                LeaderDriveOutcome::Exited(code)
                    if self.leader_verdict_gate.is_some()
                        || std::fs::read(generated_path).ok() == before =>
                {
                    return Err(CommandError::DynamicLeaderExited { code });
                }
                LeaderDriveOutcome::Exited(_) => {}
                LeaderDriveOutcome::Cancelled => {
                    return Ok(LeaderPlanResult::Finished(self.cancelled_during_leader(
                        &shared,
                        run_label,
                        worktree_used,
                    )));
                }
                LeaderDriveOutcome::Aborted => {
                    return Err(CommandError::DynamicLeaderAborted);
                }
                LeaderDriveOutcome::Failed(reason) => {
                    return Err(CommandError::DynamicLeaderFailed { reason });
                }
                LeaderDriveOutcome::Paused => {
                    // Clean stop at the leader step — no error, worktree left in
                    // place. Re-running the command starts a fresh leader.
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!(
                            "Dynamic workflow paused at the leader step. {retry} to resume \
                             with a fresh leader."
                        ),
                    });
                    return Ok(LeaderPlanResult::Finished(ExecWorkflowOutcome {
                        leader_verdict: verdict,
                        prerequisites: None,
                        workflow: format!("dynamic-{run_label}"),
                        exit_code: None,
                        worktree_used,
                    }));
                }
                LeaderDriveOutcome::Restart => {
                    // Discard any partial workflow.toml and relaunch a fresh
                    // leader with the original prompt (the repair budget resets
                    // — a user restart is not a validation failure).
                    if let Some(gate) = &self.leader_verdict_gate {
                        if verdict.is_none() {
                            gate.reset()?;
                        }
                    }
                    repair.restart();
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: "Restarting the dynamic workflow leader agent…".into(),
                    });
                    continue;
                }
            }

            if let Some((run_root, run_baseline, checkout)) = mutation_guard {
                let after = self.engines.git_engine.checkout_fingerprint(run_root)?;
                if &after != run_baseline {
                    return Err(CommandError::Other(format!(
                        "leader agent modified files in the {checkout}; dynamic pre-flight may only write under the workflow context directory. The checkout's HEAD or file contents changed."
                    )));
                }
            }
            if let Some(gate) = &self.leader_verdict_gate {
                if verdict.is_none() {
                    let mut decision = gate.evaluate(&drive).inspect_err(|error| {
                        shared.write_message(UserMessage {
                            level: MessageLevel::Error,
                            text: error.to_string(),
                        });
                    })?;
                    decision.reason = decision.reason.map(|reason| {
                        let text = verdict_redaction.redact(&reason);
                        crate::engine::acp::protocol::sanitize_terminal_text(&text)
                    });
                    shared.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!(
                            "Leader verdict: {} — {}",
                            if decision.proceed {
                                "run"
                            } else {
                                "do not run"
                            },
                            decision.reason.as_deref().unwrap_or("(no reason given)")
                        ),
                    });
                    if !decision.proceed {
                        progress.status =
                            crate::engine::workflow::actions::WorkflowStepStatus::Succeeded;
                        shared
                            .with(|f| f.report_workflow_progress(std::slice::from_ref(&progress)));
                        shared.with(|f| f.report_workflow_completed(&WorkflowOutcome::Completed));
                        return Ok(LeaderPlanResult::Finished(ExecWorkflowOutcome {
                            leader_verdict: Some(decision),
                            prerequisites: None,
                            workflow: format!("dynamic-{run_label}"),
                            exit_code: Some(0),
                            worktree_used,
                        }));
                    }
                    if let Some(reason) = &gate.proceed_refusal {
                        shared.write_message(UserMessage {
                            level: MessageLevel::Error,
                            text: reason.clone(),
                        });
                        return Err(CommandError::LeaderProceedRefused {
                            reason: reason.clone(),
                        });
                    }
                    verdict = Some(decision);
                }
            }

            // Validate: file present → parse → agent validation. The file
            // and definitions are read off the executor, then admitted.
            let admission = leader.admission;
            let mut admitted_agents = Vec::new();
            let result = match load_generated_workflow(generated_path, admission).await {
                Ok(generated) => {
                    match shared.with(|f| admit_generated_workflow(generated, admission, f)) {
                        Ok((workflow, agents)) => {
                            // Host configuration never belongs in a leader repair prompt.
                            admission.check_host_settings(&agents).await?;
                            admitted_agents = agents;
                            Ok(workflow)
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };

            match repair.record(result) {
                RepairDecision::Accepted(wf) => {
                    return Ok(LeaderPlanResult::Generated {
                        workflow: wf,
                        agents: admitted_agents,
                        verdict,
                    })
                }
                RepairDecision::Exhausted(error) => return Err(error),
                RepairDecision::Retry { attempt, error } => {
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!(
                            "workflow.toml validation failed (attempt {attempt}/{}): {error}",
                            WorkflowRepairLoop::MAX_REPAIR_ATTEMPTS
                        ),
                    });
                }
            }
        }
    }

    /// Look for — and offer to resume — a previous `--dynamic` run on this work
    /// item (WI-0115 §2).
    ///
    /// Called before admission, the worktree and the leader, so every answer
    /// is still free and nothing is changed here: `Resume` skips the leader
    /// entirely, `Fresh` hands back the previous run for the caller to clear
    /// after admission and designs a new workflow, and `Cancel` backs out of
    /// the command with the previous run untouched.
    ///
    /// `Fresh` is also the answer when there is no checkout to look inside;
    /// when the checkout is there but the run cannot be reconstructed the user
    /// is told why before the fresh design starts.
    pub(crate) fn offer_dynamic_resume(
        &self,
        run_root: &Path,
        work_item: &WorkItemContext,
        frontend: &mut dyn ExecWorkflowCommandFrontend,
    ) -> Result<DynamicResumeOutcome, CommandError> {
        if !run_root.exists() {
            return Ok(DynamicResumeOutcome::fresh());
        }
        let state_root = self.workflow_state_root_for(run_root);

        let previous = match discover_previous_dynamic_run(&state_root, work_item) {
            Ok(p) => p,
            Err(DynamicDiscoveryMiss::NothingToResume) => return Ok(DynamicResumeOutcome::fresh()),
            Err(DynamicDiscoveryMiss::IdentityMismatch(reason)) => {
                return Err(CommandError::Other(reason));
            }
            Err(DynamicDiscoveryMiss::Unusable(reason)) => {
                notify_dynamic_unavailable(work_item, &reason, frontend)?;
                return Ok(DynamicResumeOutcome::fresh());
            }
        };

        let dag = match crate::data::workflow_dag::WorkflowDag::build(&previous.workflow.steps) {
            Ok(dag) => dag,
            Err(e) => {
                notify_dynamic_unavailable(
                    work_item,
                    &format!("the saved workflow's step graph is no longer valid: {e}"),
                    frontend,
                )?;
                return Ok(DynamicResumeOutcome::fresh());
            }
        };

        let start_points = workflow_resume_start_points(&dag, &previous.state);
        if start_points.is_empty() {
            if previous.state.needs_publication_retry() {
                return Ok(DynamicResumeOutcome::Resume(Box::new(DynamicResumePlan {
                    workflow: previous.workflow,
                    workflow_path: previous.workflow_path,
                    state: previous.state,
                    dag,
                    start_step: None,
                    state_root,
                })));
            }
            notify_dynamic_unavailable(work_item, "the previous dynamic workflow ran every step to completion; there is nothing to resume", frontend)?;
            return Ok(DynamicResumeOutcome::fresh());
        }

        let prompt = WorkflowResumePrompt::new(
            crate::engine::workflow::workflow_name_for(&previous.workflow),
            work_item.number,
            Some(run_root.to_path_buf()),
            true,
            completed_step_count(&previous.state),
            previous.state.step_states.len(),
            start_points,
        )
        .with_work_item_context(Some(work_item));

        match frontend.ask_workflow_resume(&prompt)? {
            WorkflowResumeDecision::ResumeFrom(start_step) => {
                report_work_item_drift(work_item, &previous.state, frontend);
                Ok(DynamicResumeOutcome::Resume(Box::new(DynamicResumePlan {
                    workflow: previous.workflow,
                    workflow_path: previous.workflow_path,
                    state: previous.state,
                    dag,
                    start_step: Some(start_step),
                    state_root,
                })))
            }
            WorkflowResumeDecision::Fresh => {
                // The saved run is discarded only after the fresh run's
                // preflight and admission (`AbandonedDynamicRun::discard`).
                Ok(DynamicResumeOutcome::Fresh {
                    abandoned: Some(AbandonedDynamicRun {
                        state_root,
                        key: work_item.key.clone(),
                        workflow_name: crate::engine::workflow::workflow_name_for(
                            &previous.workflow,
                        ),
                        workflow_path: previous.workflow_path,
                    }),
                })
            }
            // Nothing has been created and nothing is deleted: the same
            // resume is on offer next time the command runs.
            WorkflowResumeDecision::Cancel => Ok(DynamicResumeOutcome::Cancelled),
        }
    }

    /// Where this run's `WorkflowState` (and, in dynamic mode, the saved
    /// `workflow.toml`) live — the same root [`execute_prepared`] hands the
    /// engine, so a resume reads exactly the file the previous run wrote.
    ///
    /// Safe to call before a worktree has been prepared: an unborn worktree
    /// cannot be resolved, and falling back to the path itself is the answer
    /// `resolve_root` gives once it exists — a git worktree checkout is its own
    /// root. Either way there is no state file there yet, so an early caller
    /// correctly finds nothing to resume.
    pub(crate) fn workflow_state_root_for(&self, session_root: &Path) -> PathBuf {
        if let Some(root) = &self.workflow_state_root {
            return root.clone();
        }
        // A named project keeps workflow state private to the project and
        // out of the bound repositories (F04). The same derivation is used by
        // `execute_prepared_with_outputs`, so both agree on the file.
        if let Some(pin) = self.session.project() {
            if let Ok(root) = crate::data::workflow_state_store::project_state_root(
                self.session.env(),
                pin,
                session_root,
            ) {
                return root;
            }
        }
        session_root.to_path_buf()
    }

    /// Shared tail of both dynamic paths: narrow the prepared scope, then hand the run to
    /// [`execute_prepared`]. The leader path reaches it with a freshly designed
    /// workflow; the resume path with the one recovered from disk.
    pub(crate) async fn execute_generated_workflow(
        &self,
        admission: &crate::command::commands::workflow_admission::WorkflowAdmission<'_>,
        exec: DynamicExecution,
    ) -> Result<ExecWorkflowOutcome, CommandError> {
        let DynamicExecution {
            invocation_id,
            workflow,
            workflow_path,
            work_item_context,
            work_item_overlay,
            git_root_for_scope,
            cwd,
            base_session,
            mount_path,
            worktree_path,
            lifecycle,
            worktree_git_mount,
            skip_state_resume_prompt,
            prerequisites,
            frontend,
            project,
        } = exec;
        // Generation may only narrow the reviewed startup scope.
        let mut prerequisites = prerequisites;
        prerequisites.flow.set_worktree(worktree_path.clone());
        let launched = admission.launched(&workflow)?;
        frontend.with(|frontend| {
            prerequisites.narrow_to(&workflow, &launched, &base_session, frontend)
        })?;
        drop(launched);
        self.record_prerequisite_report(&prerequisites.report).await;

        let prepared = PreparedRun {
            invocation_id,
            workflow,
            workflow_path,
            work_item_context: Some(work_item_context),
            work_item_overlay,
            // The CLI overlay list (includes the implied context(workflow)).
            cli_typed: admission.overlays().to_vec(),
            access: admission.access(),
            // The generated (or resumed) workflow's agents as its admission
            // admitted them, in the repair loop or on resume.
            definitions: admission.admitted_definitions(),
            mount_path,
            worktree_path,
            worktree_lifecycle: lifecycle,
            worktree_git_mount,
            git_root_for_scope,
            cwd,
            original_session: base_session,
            skip_state_resume_prompt,
            agent_authored: true,
            prerequisites,
            project,
        };
        // Generation and execution each retain a full admitted session.
        // Heap-own the execution future so handing over a generated run
        // does not copy both states through the executor thread stack.
        Box::pin(self.execute_prepared(admission.flags(), prepared, frontend)).await
    }

    /// The dynamic run was cancelled before its generated workflow started:
    /// report it the way the engine reports a cancelled run, exit code 130.
    fn cancelled_during_leader(
        &self,
        shared: &SharedWorkflowFrontend,
        wi_key: &str,
        worktree_used: bool,
    ) -> ExecWorkflowOutcome {
        {
            let mut g = shared.lock().unwrap();
            g.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: "Dynamic workflow cancelled during the leader step".into(),
            });
            g.report_workflow_completed(&WorkflowOutcome::Cancelled);
        }
        ExecWorkflowOutcome {
            leader_verdict: None,
            prerequisites: None,
            workflow: format!("dynamic-{wi_key}"),
            exit_code: Some(crate::data::command_status::CANCELLED_EXIT_CODE),
            worktree_used,
        }
    }

    /// What every leader attempt of one run launches with, decided once:
    /// mounts, overlays, the outputs directory and the policy step (whose
    /// notices are shown once). Each attempt adds only its prompt.
    fn prepare_leader(
        &self,
        leader: &LeaderLaunch<'_>,
        definition: &crate::engine::agent::ResolvedAgent,
        shared: &SharedWorkflowFrontend,
    ) -> Result<PreparedLeader, CommandError> {
        let LeaderLaunch {
            admission,
            session,
            admitted,
            agent,
            model,
            image_git_root,
            work_item_overlay,
            project_plan,
            worktree_git_mount,
            ..
        } = *leader;
        // The leader shares the command's outputs directory with the steps it
        // designs (WI 0137 §3); it is created here, never cleared.
        let mut command_mounts = leader.extra_mounts.clone();
        if let Some(TypedOverlay::Directory(directory)) = work_item_overlay {
            command_mounts.push(directory.clone());
        }
        // A Default run's linked worktree needs its repository's Git
        // directory, as every step gets. The leader only designs the
        // workflow, so it may read history but never commit.
        let _ = worktree_git_mount; // The engine derives the read-only plan.
        let system_prompt = match self.output_dir.as_ref() {
            Some(dir) => {
                crate::data::fs::command_outputs::prepare_output_dir(dir, false).map_err(
                    |source| crate::data::error::DataError::Io {
                        path: dir.clone(),
                        source,
                    },
                )?;
                command_mounts.push(crate::data::fs::command_outputs::output_dir_overlay(dir));
                Some(crate::engine::context_prompt::with_outputs_section(
                    leader.system_prompt.clone(),
                    crate::engine::context_prompt::OutputsPromptRole::Leader,
                ))
            }
            None => leader.system_prompt.clone(),
        };

        let collected = admission.collected_overlays()?.clone();
        crate::command::commands::launch_policy::report_docker_requests(
            &collected.docker,
            &mut **shared.lock().unwrap(),
        );
        // The leader sees the same configured directories and skills as the
        // steps it designs. SSH directories are left out: it only writes
        // `workflow.toml` and never needs push credentials.
        // The leader's modes by the policy step workflow admission already ran
        // for it (`--dynamic` implies yolo; only an explicit one authorizes a
        // strict agent, and an undeliverable default is not in effect).
        let outcome = admission.policy(definition, admitted)?;
        for note in &outcome.notices {
            shared.lock().unwrap().write_message(note.clone());
        }
        let mut run_opts = AgentRunOptions {
            agent_flags_origin: Some(super::factory::flag_origin(
                &super::factory::workflow_agent_flags(
                    &self.session,
                    self.flags.agent.clone(),
                    self.flags.agent_flags.clone(),
                ),
            )),
            command_secrets: self.engines.command_secrets(),
            directory_overlays: collected.directories,
            ssh_directories: leader.ssh_directories.clone(),
            overlay_declarations: collected.declarations,
            include_all_skills: collected.include_all_skills,
            named_skills: collected.named_skills,
            env_passthrough: (!collected.env_passthrough.is_empty())
                .then_some(collected.env_passthrough),
            yolo_authorized: self.flags.yolo_authorized,
            model: model.map(|m| m.to_string()),
            allow_docker: self.flags.allow_docker,
            non_interactive: self.flags.non_interactive,
            structured_output: self.output_dir.is_some(),
            image_tag_override: Some(super::factory::workflow_agent_image_tag(
                session,
                image_git_root,
                agent.as_str(),
            )),
            // The leader mounts the same plan, at the primary cwd, as every
            // generated step; its project prompt section is built from it.
            workspace_plan: project_plan.cloned(),
            command_mounts,
            system_prompt,
            context_overlays: leader.context_overlays.clone(),
            // From the invoking session, not the worktree `session` (see
            // `workflow_agent_flags`). `--agent-flag` reaches the leader only
            // when it is the selected agent (`--agent`, else config).
            agent_flags: Some(
                super::factory::workflow_agent_flags(
                    &self.session,
                    self.flags.agent.clone(),
                    self.flags.agent_flags.clone(),
                )
                .agent_flags(agent.as_str()),
            ),
            grant_env: leader.grant_env.clone(),
            ..Default::default()
        };
        outcome.apply_modes(&mut run_opts);
        Ok(PreparedLeader {
            options: run_opts,
            policy: outcome.policy,
            definition: definition.clone(),
        })
    }

    /// Launch a single leader/repair agent container and drive it through the
    /// same stuck → yolo countdown → auto-advance pipeline a workflow step
    /// uses. The container is killed when the countdown advances (WI-0092 §8).
    #[allow(clippy::too_many_arguments)] // One drive owns the leader's whole launch context.
    pub(crate) async fn drive_leader_agent(
        &self,
        leader: &LeaderLaunch<'_>,
        prepared: &PreparedLeader,
        shared: SharedWorkflowFrontend,
        prompt: &str,
        label: &str,
        engine_rx: &mut tokio::sync::mpsc::UnboundedReceiver<EngineRequest>,
        verdict_redaction: &crate::engine::auth::redaction::RedactionSet,
    ) -> Result<LeaderDriveOutcome, CommandError> {
        use crate::engine::agent_runtime::execution::{StuckEvent, KILLED_EXIT_CODE};
        let LeaderLaunch {
            session,
            agent,
            launched,
            ..
        } = *leader;

        let mut run_opts = prepared.options.clone();
        run_opts.initial_prompt = Some(prompt.to_string());
        if agent.as_str() == "aw" {
            let engine = crate::command::commands::workspace_access::agent_engine_for(
                prepared.policy.workspace_access,
                &self.engines.agent_engine,
            );
            let inspection = crate::command::commands::aw_manifest_trust::inspect(
                &engine, session, agent, &run_opts,
            )
            .await?;
            shared.with(|f| {
                let can_ask = !self.unattended(f);
                crate::command::commands::aw_manifest_trust::review_with_access(
                    inspection,
                    session,
                    &mut run_opts,
                    f,
                    can_ask,
                )
            })?;
        }
        // The credentials step every launch shares (never a host refresh:
        // only a workflow step runs the pre-step guard).
        let credentials = crate::command::launch::credentials::resolve(
            &self.engines,
            &self.engines.agent_engine,
            session,
            agent,
            &prepared.definition,
        )
        .await?;
        // The leader's modes come from the policy step above, which the
        // build step reports. `label` names the role.
        let mut reports = shared.launch_reports();
        let unattended = shared.with(|f| self.unattended(f));
        let gate = crate::command::launch::build_workflow_agent(
            &self.engines,
            crate::command::launch::BuildRequest {
                agent: agent.clone(),
                definition: prepared.definition.clone(),
                window_step: Some(label.to_owned()),
                run_opts,
                session: session.clone(),
                launch_engine: Arc::new(
                    (*crate::command::commands::workspace_access::agent_engine_for(
                        leader.admitted.access,
                        &self.engines.agent_engine,
                    ))
                    .clone()
                    .with_workspace_exclusion_session(self.session.clone()),
                ),
                credentials,
                policy: prepared.policy,
                step: None,
                identity: self.container_identity.clone(),
                host_settings: self.host_settings.clone(),
                recovery: crate::command::launch::RecoveryContext::workflow(session, unattended),
            },
            unattended,
            &self.cancel,
            &mut reports,
        )
        .await;
        reports.replay();
        // The shared start gate: a cancel during the build starts nothing.
        let (gate, credential) = gate?;
        let instance = match gate {
            crate::command::launch::StartGate::Start(instance) => instance,
            crate::command::launch::StartGate::Cancelled { cleanup } => {
                if let Some(cleanup) = cleanup {
                    shared.lock().unwrap().write_message(UserMessage {
                        level: MessageLevel::Warning,
                        text: format!("dynamic workflow {label}: {cleanup}; its prepared resources may remain"),
                    });
                }
                return Ok(LeaderDriveOutcome::Cancelled);
            }
        };

        shared.lock().unwrap().write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!(
                "Launching dynamic workflow {label} agent ({})…",
                agent.as_str()
            ),
        });
        shared.lock().unwrap().set_pty_active(true);

        if self.leader_verdict_gate.is_some() {
            verdict_redaction.absorb(&instance.output_redaction());
        }
        let proxy = AgentFrontendProxy::new(shared.clone()).with_source(
            crate::data::execution_event::EventSource::phase(
                crate::data::execution_event::EventSourcePhase::Leader,
            ),
        );
        let mut execution = match instance.run_with_frontend(Box::new(proxy)) {
            Ok(e) => e,
            Err(e) => {
                let mut g = shared.lock().unwrap();
                g.set_pty_active(false);
                g.replay_queued();
                return Err(CommandError::from(e));
            }
        };

        launched.mark();
        let output_tail = execution.output_tail();
        let cancel = execution.cancel_handle();
        let mut stuck_rx = shared.with(|frontend| {
            crate::engine::workflow::frontend::watch_sequential_agent(frontend, &execution)
        });
        let mut reports = LeaderReportWatch::new(execution.program_status_tracker());
        let handle = execution.handle().clone();
        let (wait_tx, mut wait_rx) = tokio::sync::oneshot::channel::<LeaderExit>();
        let wait_task = tokio::spawn(async move {
            let exit = execution
                .wait()
                .await
                .map(|info| info.exit_code)
                .map_err(|e| e.to_string());
            let _ = wait_tx.send(exit);
        });

        // Each `break` ends the leader one of two ways: it exited on its own
        // (`Ran`, its exit already reported), or awman stops it (`Stop`)
        // through the stop step every cancellation shares, below. The
        // container window never closes on a stuck state or while a countdown
        // is still running: those paths `continue`.
        // A board that could not be read (Ctrl-C answers `Aborted`) stops
        // the leader too: the error ends the drive once the leader is reaped.
        enum LeaderEnd {
            Ran(LeaderDriveOutcome),
            Stop(Result<LeaderDriveOutcome, CommandError>),
        }
        let exited = |exit: LeaderExit,
                      problem: &Option<EffectiveStatus>,
                      stuck_rx: &mut tokio::sync::broadcast::Receiver<StuckEvent>,
                      reports: &LeaderReportWatch| {
            let mut problem = problem.clone();
            let pending = crate::engine::workflow::program_status::drain_pending_reports(stuck_rx);
            let final_status = reports
                .tracker
                .as_ref()
                .and_then(crate::engine::workflow::program_status::final_tracker_status);
            for status in pending.into_iter().chain(final_status) {
                shared.with(|f| f.report_agent_status(label, status.as_ref()));
                problem = status.filter(|status| status.state.is_problem());
            }
            shared
                .lock()
                .unwrap()
                .report_container_exited(*exit.as_ref().unwrap_or(&-1));
            // A problem the leader reported outranks its exit code, and a
            // wait that failed is a failed leader, never an exit code.
            LeaderEnd::Ran(match (&problem, exit) {
                (Some(p), _) => LeaderDriveOutcome::Failed(reported_failure_reason(p)),
                (None, Ok(code)) => LeaderDriveOutcome::Exited(code),
                (None, Err(reason)) => {
                    LeaderDriveOutcome::Failed(format!("waiting for the leader failed: {reason}"))
                }
            })
        };
        let control_board = || {
            show_leader_control_board(&shared, label)
                .transpose()
                .map(LeaderEnd::Stop)
        };
        // WI 0141: the leader's last reported problem (`blocked`/`error`),
        // and a report a countdown handed back for a fresh decision.
        let mut reported_problem: Option<EffectiveStatus> = None;
        let mut pending_report: Option<Option<EffectiveStatus>> = None;
        let end = loop {
            // Every countdown starts from one of two causes: a report that
            // calls for one, or silence. One rule (`after_leader_countdown`)
            // decides what its result does to the leader.
            let cause = if let Some(status) = pending_report.take() {
                // The leader reports its own status: the same table a workflow
                // step gets (`engine::workflow::program_status`). The leader
                // always runs under yolo, so there is no board to open.
                shared
                    .lock()
                    .unwrap()
                    .report_agent_status(label, status.as_ref());
                reported_problem = status.as_ref().filter(|s| s.state.is_problem()).cloned();
                let attended = shared.with(|f| !self.unattended(f));
                let response = reports.response(status.as_ref(), attended);
                if let Some(s) = &status {
                    narrate_leader_report(&shared, label, s, response);
                }
                let ReportedResponse::Countdown(kind) = response else {
                    continue;
                };
                LeaderCountdownCause::Report(kind)
            } else {
                tokio::select! {
                    biased;
                    exit = &mut wait_rx => break exited(leader_exit(exit), &reported_problem, &mut stuck_rx, &reports),
                    // After `wait_rx` (the loop is biased): a leader that
                    // already exited is reported first.
                    _ = self.cancel.cancelled() => break LeaderEnd::Stop(Ok(LeaderDriveOutcome::Cancelled)),
                    ev = stuck_rx.recv() => {
                        match ev {
                            Ok(StuckEvent::Stuck) => LeaderCountdownCause::Silence,
                            Ok(StuckEvent::Reported(status)) => {
                                pending_report = Some(status);
                                continue;
                            }
                            Ok(StuckEvent::Unstuck) => continue,
                            Ok(StuckEvent::StartupGraceExpired) => {
                                // The io bridge already killed the container.
                                shared
                                    .lock()
                                    .unwrap()
                                    .report_container_exited(KILLED_EXIT_CODE);
                                break LeaderEnd::Ran(LeaderDriveOutcome::StartupExpired);
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                let exit = leader_exit((&mut wait_rx).await);
                                break exited(exit, &reported_problem, &mut stuck_rx, &reports);
                            }
                        }
                    }
                    // Ctrl-W while the leader is actively running (not stuck):
                    // open the Workflow Control Board on request.
                    Some(req) = engine_rx.recv() => {
                        if let EngineRequest::OpenControlBoard { .. } = req {
                            if let Some(end) = control_board() {
                                break end;
                            }
                        }
                        continue;
                    }
                }
            };
            let countdown = run_leader_yolo_countdown(
                &shared,
                &mut wait_rx,
                &mut stuck_rx,
                engine_rx,
                &self.cancel,
                label,
                cause.kind(),
                &mut reports,
                shared.with(|f| !self.unattended(f)),
            )
            .await;
            if matches!(
                countdown,
                LeaderCountdownOutcome::Dismissed | LeaderCountdownOutcome::ShowControlBoard
            ) {
                reports.dismiss(cause.kind());
            }
            match after_leader_countdown(
                cause,
                countdown,
                self.cancel.is_cancelled(),
                &mut reported_problem,
            ) {
                AfterLeaderCountdown::Stop(outcome) => break LeaderEnd::Stop(Ok(outcome)),
                AfterLeaderCountdown::Exited(exit) => {
                    break exited(exit, &reported_problem, &mut stuck_rx, &reports)
                }
                AfterLeaderCountdown::Continue => continue,
                AfterLeaderCountdown::Report(next) => {
                    pending_report = Some(next);
                    continue;
                }
                AfterLeaderCountdown::ControlBoard => match control_board() {
                    Some(end) => break end,
                    None => continue,
                },
            }
        };
        let outcome = match end {
            LeaderEnd::Ran(outcome) => Ok(outcome),
            LeaderEnd::Stop(outcome) => {
                if let Err(e) = crate::engine::agent_runtime::session::stop_cancelled_agent(
                    Arc::clone(&self.engines.runtime),
                    handle,
                    cancel,
                    None,
                )
                .await
                {
                    shared.lock().unwrap().write_message(
                        crate::command::commands::agent_setup::stop_failed_message("leader", &e),
                    );
                }
                shared
                    .lock()
                    .unwrap()
                    .report_container_exited(KILLED_EXIT_CODE);
                outcome
            }
        };

        // A stop request is not proof that the process has exited. Reap the
        // leader before a repair/restart or workflow can reuse its workspace.
        let waited = wait_task.await;
        let mut g = shared.lock().unwrap();
        g.set_pty_active(false);
        g.replay_queued();
        waited.map_err(|error| CommandError::Other(format!("leader wait task failed: {error}")))?;
        if matches!(outcome, Ok(LeaderDriveOutcome::Exited(code)) if code != 0) {
            if let (Some(credential), Some(tail), Some(spec)) = (
                credential,
                output_tail,
                crate::engine::auth::keychain::refreshable_spec_for(agent),
            ) {
                if (spec.is_auth_failure)(&tail.snapshot_text()) {
                    return Ok(LeaderDriveOutcome::AuthRejected(credential));
                }
            }
        }
        outcome
    }
}

/// Build a leader-scoped Workflow Control Board, present it, and return the
/// drive outcome the user's choice ends the leader with; `None` (Esc) keeps
/// the leader running, and the frontend rebinds its PTY. Every terminal
/// choice — and a board that could not be read, Ctrl-C included — stops the
/// leader through the shared stop step. Because the leader phase has no
/// `WorkflowEngine`/`WorkflowState`, a synthetic single-step state is
/// constructed so the shared `show_workflow_control_board` renderer has a
/// running step to name.
pub(crate) fn show_leader_control_board(
    shared: &SharedWorkflowFrontend,
    label: &str,
) -> Result<Option<LeaderDriveOutcome>, CommandError> {
    use crate::data::workflow_state::{StepState, WorkflowState};

    let mut state = WorkflowState::new(label.to_string(), &[], String::new(), None);
    state.set_status(label, StepState::Running { container_id: None });

    // `can_dismiss` keeps the full diamond board (not the lightweight step
    // confirm) and enables the Esc/Dismiss + Pause footer. Only the actions
    // meaningful before a workflow exists are offered.
    let available = AvailableActions {
        can_launch_next: true,
        launch_next_label: Some("Start dynamic workflow".to_string()),
        can_restart_current_step: true,
        can_pause: true,
        can_abort: true,
        can_dismiss: true,
        focused_step: Some(label.to_string()),
        requested_by_user: true,
        ..Default::default()
    };

    let action = shared
        .lock()
        .unwrap()
        .show_workflow_control_board(&state, &available);
    leader_board_outcome(action)
}

/// What the leader board's answer does to the leader. Ctrl-C at the board
/// (the CLI answers `Aborted`) and any other failed read are errors: the
/// caller stops the leader and ends the run with them (Ctrl-C exits 130), as
/// the static engine's board does.
fn leader_board_outcome(
    action: Result<NextAction, crate::engine::error::EngineError>,
) -> Result<Option<LeaderDriveOutcome>, CommandError> {
    Ok(match action.map_err(CommandError::from)? {
        // Right arrow: stop the leader and start the generated workflow.
        NextAction::LaunchNext => Some(LeaderDriveOutcome::AdvancedByUser),
        // Up arrow: restart the leader agent from scratch.
        NextAction::RestartCurrentStep => Some(LeaderDriveOutcome::Restart),
        // `[a]`: abort the dynamic invocation with an error.
        NextAction::Abort => Some(LeaderDriveOutcome::Aborted),
        // `[p]`: stop cleanly; resumable by re-running.
        NextAction::Pause => Some(LeaderDriveOutcome::Paused),
        // Dismiss, or any action not valid before a workflow exists
        // (Continue/CancelToPrevious/Finish), just closes the board.
        _ => None,
    })
}

/// How the leader's wait ended: its exit code, or why waiting failed.
pub(crate) type LeaderExit = Result<i32, String>;

/// The leader's exit from its wait task's channel; a dropped channel is a
/// failed wait.
fn leader_exit(received: Result<LeaderExit, tokio::sync::oneshot::error::RecvError>) -> LeaderExit {
    received.unwrap_or_else(|_| Err("the leader's wait task ended without a result".into()))
}

/// Result of the leader yolo countdown.
#[derive(Clone)]
pub(crate) enum LeaderCountdownOutcome {
    /// Countdown expired or user advanced — kill the container and proceed
    /// (or, for an `AgentBlocked`/`AgentError` countdown, fail the leader).
    Advance,
    /// The leader container exited on its own (with this exit) during the
    /// countdown.
    Completed(LeaderExit),
    /// The leader resumed output (`Unstuck`) — cancel the countdown. Only a
    /// silence or `AgentError` countdown recovers on output.
    Recovered,
    /// The user dismissed the countdown (Esc): keep the leader running,
    /// nothing advances.
    Dismissed,
    /// The leader sent an OSC 7501 report calling for a different response.
    Superseded(Option<EffectiveStatus>),
    /// The user pressed Ctrl-W — cancel the countdown and open the WCB.
    ShowControlBoard,
    /// The command was cancelled during the countdown.
    Cancelled,
}

/// Why a leader countdown runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaderCountdownCause {
    /// The leader reported a status that calls for this countdown.
    Report(CountdownKind),
    /// The leader went silent (`StuckEvent::Stuck`).
    Silence,
}

impl LeaderCountdownCause {
    fn kind(self) -> CountdownKind {
        match self {
            Self::Report(kind) => kind,
            Self::Silence => CountdownKind::StuckStep,
        }
    }
}

/// What the leader loop does once a countdown ends.
#[derive(Debug, PartialEq)]
pub(crate) enum AfterLeaderCountdown {
    /// awman stops the leader with this outcome.
    Stop(LeaderDriveOutcome),
    /// The leader exited on its own with this exit.
    Exited(LeaderExit),
    /// Keep the leader running.
    Continue,
    /// A new report decides from here on.
    Report(Option<EffectiveStatus>),
    /// Open the Workflow Control Board in the countdown's place.
    ControlBoard,
}

/// The one rule for a finished leader countdown, whatever started it.
///
/// - A cancel during the countdown (or one racing its end) stops the leader
///   through the runtime; it is never treated as an ordinary leader exit.
/// - An advance after a report fails the leader with the problem it reported
///   (a `done` report has none, so it advances); an advance after silence
///   always advances.
/// - Output during an `AgentError` countdown is the agent recovering, so the
///   reported error no longer stands.
fn after_leader_countdown(
    cause: LeaderCountdownCause,
    countdown: LeaderCountdownOutcome,
    cancelled: bool,
    reported_problem: &mut Option<EffectiveStatus>,
) -> AfterLeaderCountdown {
    if cancelled {
        return AfterLeaderCountdown::Stop(LeaderDriveOutcome::Cancelled);
    }
    match countdown {
        LeaderCountdownOutcome::Advance => {
            AfterLeaderCountdown::Stop(match (cause, reported_problem) {
                (LeaderCountdownCause::Report(_), Some(p)) => {
                    LeaderDriveOutcome::Failed(reported_failure_reason(p))
                }
                _ => LeaderDriveOutcome::Advanced,
            })
        }
        LeaderCountdownOutcome::Completed(exit) => AfterLeaderCountdown::Exited(exit),
        LeaderCountdownOutcome::Recovered => {
            if cause == LeaderCountdownCause::Report(CountdownKind::AgentError) {
                *reported_problem = None;
            }
            AfterLeaderCountdown::Continue
        }
        // The leader started reporting mid-countdown: its report decides.
        LeaderCountdownOutcome::Superseded(next) => AfterLeaderCountdown::Report(next),
        LeaderCountdownOutcome::Dismissed => AfterLeaderCountdown::Continue,
        LeaderCountdownOutcome::Cancelled => {
            AfterLeaderCountdown::Stop(LeaderDriveOutcome::Cancelled)
        }
        // Ctrl-W during the countdown: cancel it and open the WCB instead.
        LeaderCountdownOutcome::ShowControlBoard => AfterLeaderCountdown::ControlBoard,
    }
}

/// Narrate a leader report the way the workflow engine narrates a step's.
fn narrate_leader_report(
    shared: &SharedWorkflowFrontend,
    label: &str,
    status: &EffectiveStatus,
    response: ReportedResponse,
) {
    let what = describe_status(status);
    let (level, text) = match response {
        ReportedResponse::Countdown(kind) => {
            let secs = countdown_duration(kind).as_secs();
            if kind == CountdownKind::AgentDone {
                (
                    MessageLevel::Info,
                    format!("Leader '{label}': agent reported {what}; advancing in {secs}s"),
                )
            } else {
                (
                    MessageLevel::Warning,
                    format!("Leader '{label}': agent reported {what}; failing in {secs}s"),
                )
            }
        }
        ReportedResponse::NeedsYou => (
            MessageLevel::Warning,
            format!(
                "Leader '{label}' needs you: agent reported {what}. Answer in the container \
                 or use the workflow control board"
            ),
        ),
        ReportedResponse::AwaitRepair => (
            MessageLevel::Warning,
            format!(
                "Leader '{label}': agent reported {what}; waiting for repair or a control-board action"
            ),
        ),
        ReportedResponse::Resume
        | ReportedResponse::ConfirmAdvance
        | ReportedResponse::ProblemBoard => return,
    };
    shared
        .lock()
        .unwrap()
        .write_message(UserMessage { level, text });
}

/// Report policy state belongs to one leader/repair execution, just as it
/// belongs to one ordinary workflow execution.
struct LeaderReportWatch {
    arm: CompletionArm,
    last: Option<EffectiveStatus>,
    tracker: Option<crate::engine::agent_runtime::program_status::SharedProgramStatusTracker>,
}
impl LeaderReportWatch {
    fn new(
        tracker: Option<crate::engine::agent_runtime::program_status::SharedProgramStatusTracker>,
    ) -> Self {
        Self {
            arm: CompletionArm::new(),
            last: None,
            tracker,
        }
    }
    fn response(&mut self, status: Option<&EffectiveStatus>, attended: bool) -> ReportedResponse {
        let admission = self
            .arm
            .admit(status, tracker_working_epoch(self.tracker.as_ref()));
        self.last = status.cloned();
        let response = respond_to_report(status, true, attended);
        if (admission == ReportAdmission::BeforeWorking && is_completion_response(response))
            || (admission == ReportAdmission::DismissedRepeat
                && matches!(response, ReportedResponse::Countdown(_)))
        {
            ReportedResponse::Resume
        } else {
            response
        }
    }
    fn dismiss(&mut self, kind: CountdownKind) {
        let epoch = tracker_working_epoch(self.tracker.as_ref());
        self.arm.dismiss(kind, self.last.as_ref(), epoch);
    }
}

/// Drive a leader countdown, reusing the same
/// `WorkflowFrontend::yolo_countdown_tick` pipeline as a workflow step:
/// 60 seconds for silence (`StuckStep`) and the agent-problem kinds, the
/// short `AgentDone` duration after a `done` report. The right-arrow /
/// advance action carries the "Start dynamic workflow" label via
/// [`AvailableActions::launch_next_label`].
#[allow(clippy::too_many_arguments)] // The execution channels and its report watch stay borrowed together.
async fn run_leader_yolo_countdown(
    shared: &SharedWorkflowFrontend,
    wait_rx: &mut tokio::sync::oneshot::Receiver<LeaderExit>,
    stuck_rx: &mut tokio::sync::broadcast::Receiver<
        crate::engine::agent_runtime::execution::StuckEvent,
    >,
    engine_rx: &mut tokio::sync::mpsc::UnboundedReceiver<EngineRequest>,
    cancel: &tokio_util::sync::CancellationToken,
    step_name: &str,
    kind: CountdownKind,
    reports: &mut LeaderReportWatch,
    attended: bool,
) -> LeaderCountdownOutcome {
    use crate::engine::agent_runtime::execution::StuckEvent;
    use crate::engine::workflow::actions::YoloTickOutcome;

    let total = countdown_duration(kind);
    let tick = Duration::from_millis(200);
    // A fixed deadline: reports, stuck events and engine requests that wake
    // the loop between ticks neither freeze nor stretch the countdown.
    let deadline = tokio::time::Instant::now() + total;
    shared
        .lock()
        .unwrap()
        .yolo_countdown_started(step_name, kind);

    let outcome = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let tick_result = shared
            .lock()
            .unwrap()
            .yolo_countdown_tick(step_name, remaining, total);
        match tick_result {
            Ok(YoloTickOutcome::Continue) => {}
            Ok(YoloTickOutcome::AdvanceNow) => break LeaderCountdownOutcome::Advance,
            Ok(YoloTickOutcome::Cancel) => break LeaderCountdownOutcome::Dismissed,
            Err(_) => break LeaderCountdownOutcome::Advance,
        }
        if remaining.is_zero() {
            break LeaderCountdownOutcome::Advance;
        }

        tokio::select! {
            biased;
            exit = &mut *wait_rx => {
                break LeaderCountdownOutcome::Completed(leader_exit(exit));
            }
            _ = cancel.cancelled() => break LeaderCountdownOutcome::Cancelled,
            ev = stuck_rx.recv() => {
                match ev {
                    Ok(StuckEvent::Reported(status)) => {
                        if reports.response(status.as_ref(), attended)
                            != ReportedResponse::Countdown(kind)
                        {
                            break LeaderCountdownOutcome::Superseded(status);
                        }
                    }
                    Ok(StuckEvent::Unstuck)
                        if matches!(kind, CountdownKind::StuckStep | CountdownKind::AgentError) =>
                    {
                        break LeaderCountdownOutcome::Recovered
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
                }
            }
            Some(req) = engine_rx.recv() => {
                if let EngineRequest::OpenControlBoard { .. } = req {
                    break LeaderCountdownOutcome::ShowControlBoard;
                }
            }
            _ = tokio::time::sleep(tick.min(remaining)) => {}
        }
    };

    shared.lock().unwrap().yolo_countdown_finished(step_name);
    outcome
}

#[cfg(test)]
mod resolver_tests {
    use super::*;
    use crate::data::fs::hash::sha256_hex;
    use crate::data::workflow_state::WorkflowState;
    use crate::data::workflow_state_store::WorkflowStateStore;
    use awman_test_support::{TestCase, TestSandbox};

    fn context(key: String, source_id: &str, body: &str) -> WorkItemContext {
        WorkItemContext {
            number: Some(7),
            identifier: None,
            key,
            title: "Seven".into(),
            source_id: source_id.into(),
            content_hash: sha256_hex(body.as_bytes()),
            content: body.into(),
        }
    }
    fn saved_run(root: &Path, context: &WorkItemContext) {
        let raw = "[[steps]]\nname = 'run'\nprompt = 'implement'\n";
        let workflow =
            Workflow::parse(raw, crate::data::workflow_definition::WorkflowFormat::Toml).unwrap();
        let mut state = WorkflowState::new(
            crate::engine::workflow::workflow_name_for(&workflow),
            &workflow.steps,
            "hash".into(),
            context.number,
        );
        state.work_item_key = Some(context.key.clone());
        state.work_item_source_id = Some(context.source_id.clone());
        state.work_item_content_hash = Some(context.content_hash.clone());
        WorkflowStateStore::at_git_root(root).save(&state).unwrap();
        let path = crate::data::fs::WorkflowDirs::dynamic_workflow_path_for_key(root, &context.key)
            .unwrap();
        std::fs::write(path, raw).unwrap();
    }
    #[test]
    fn local_and_github_seven_have_independent_resume_artifacts() {
        let s = TestSandbox::for_test(TestCase::component(
            "dynamic::resolver_tests::local_and_github_seven_have_independent_resume_artifacts",
        ));
        let local = context(
            "0007".into(),
            "local:aspec/work-items/0007-seven.md",
            "local",
        );
        let github = context(
            crate::command::work_item::remote_work_item_key("https://github.com/o/r/issues/7"),
            "https://github.com/o/r/issues/7",
            "remote",
        );
        saved_run(&s.work(), &local);
        assert!(matches!(
            discover_previous_dynamic_run(&s.work(), &github),
            Err(DynamicDiscoveryMiss::NothingToResume)
        ));
        saved_run(&s.work(), &github);
        assert_eq!(
            discover_previous_dynamic_run(&s.work(), &local)
                .unwrap()
                .state
                .work_item_source_id
                .as_deref(),
            Some(local.source_id.as_str())
        );
        assert_eq!(
            discover_previous_dynamic_run(&s.work(), &github)
                .unwrap()
                .state
                .work_item_source_id
                .as_deref(),
            Some(github.source_id.as_str())
        );
        clear_dynamic_resume_artifacts(
            &s.work(),
            &github,
            &crate::engine::workflow::workflow_name_for(
                &discover_previous_dynamic_run(&s.work(), &github)
                    .unwrap()
                    .workflow,
            ),
        );
        assert!(discover_previous_dynamic_run(&s.work(), &local).is_ok());
        assert!(matches!(
            discover_previous_dynamic_run(&s.work(), &github),
            Err(DynamicDiscoveryMiss::NothingToResume)
        ));
        s.finish();
    }
    #[test]
    fn resume_refuses_a_full_identity_mismatch_even_when_the_key_matches() {
        let s = TestSandbox::for_test(TestCase::component("dynamic::resolver_tests::resume_refuses_a_full_identity_mismatch_even_when_the_key_matches"));
        let original = context("0007".into(), "local:one/0007-seven.md", "original");
        saved_run(&s.work(), &original);
        let changed = context(original.key.clone(), "local:two/0007-seven.md", "changed");
        assert!(matches!(
            discover_previous_dynamic_run(&s.work(), &changed),
            Err(DynamicDiscoveryMiss::IdentityMismatch(_))
        ));
        s.finish();
    }
    #[derive(Default)]
    struct Messages(Vec<UserMessage>);
    impl UserMessageSink for Messages {
        fn write_message(&mut self, message: UserMessage) {
            self.0.push(message);
        }
        fn replay_queued(&mut self) {}
    }
    #[test]
    fn changed_content_is_reported_without_changing_the_saved_design() {
        let s = TestSandbox::for_test(TestCase::component("dynamic::resolver_tests::changed_content_is_reported_without_changing_the_saved_design"));
        let original = context("0007".into(), "local:0007-seven.md", "original");
        saved_run(&s.work(), &original);
        let changed = context(original.key.clone(), &original.source_id, "changed");
        let previous = discover_previous_dynamic_run(&s.work(), &changed).unwrap();
        let mut messages = Messages::default();
        report_work_item_drift(&changed, &previous.state, &mut messages);
        assert_eq!(messages.0.len(), 1);
        assert!(messages.0[0].text.contains("changed"));
        assert_eq!(
            previous.state.work_item_content_hash.as_deref(),
            Some(original.content_hash.as_str())
        );
        let mut legacy = previous.state;
        legacy.work_item_content_hash = None;
        report_work_item_drift(&changed, &legacy, &mut messages);
        assert!(messages.0[1].text.contains("unavailable"));
        s.finish();
    }
}

#[cfg(test)]
mod leader_countdown_tests {
    use super::*;
    use crate::data::program_status::ProgramState;

    fn problem(state: ProgramState) -> Option<EffectiveStatus> {
        Some(EffectiveStatus {
            state,
            kind: None,
            progress: None,
            msg: None,
            app: None,
            id: None,
        })
    }

    const BLOCKED: LeaderCountdownCause = LeaderCountdownCause::Report(CountdownKind::AgentBlocked);
    const ERROR: LeaderCountdownCause = LeaderCountdownCause::Report(CountdownKind::AgentError);
    const DONE: LeaderCountdownCause = LeaderCountdownCause::Report(CountdownKind::AgentDone);
    const SILENCE: LeaderCountdownCause = LeaderCountdownCause::Silence;

    #[test]
    fn dynamic_leader_completion_requires_work_and_dismissal_rearms_per_transition() {
        let mut reports = LeaderReportWatch::new(None);
        let done = problem(ProgramState::Done);
        assert_eq!(
            reports.response(done.as_ref(), false),
            ReportedResponse::Resume
        );
        assert_eq!(
            reports.response(problem(ProgramState::Idle).as_ref(), true),
            ReportedResponse::Resume
        );
        assert_eq!(
            reports.response(problem(ProgramState::Working).as_ref(), false),
            ReportedResponse::Resume
        );
        assert_eq!(
            reports.response(done.as_ref(), false),
            ReportedResponse::Countdown(CountdownKind::AgentDone)
        );
        reports.dismiss(CountdownKind::AgentDone);
        assert_eq!(
            reports.response(done.as_ref(), false),
            ReportedResponse::Resume
        );
        reports.response(problem(ProgramState::Working).as_ref(), false);
        assert_eq!(
            reports.response(done.as_ref(), false),
            ReportedResponse::Countdown(CountdownKind::AgentDone)
        );
        let mut retry = LeaderReportWatch::new(None);
        assert_eq!(
            retry.response(done.as_ref(), false),
            ReportedResponse::Resume
        );
        assert_eq!(
            retry.response(problem(ProgramState::Blocked).as_ref(), false),
            ReportedResponse::Countdown(CountdownKind::AgentBlocked)
        );
    }

    /// Same-kind reports arriving faster than the 200 ms tick neither freeze
    /// nor stretch the leader's countdown: it ends at its own deadline.
    #[tokio::test(start_paused = true)]
    async fn frequent_same_kind_reports_never_stall_the_leader_countdown() {
        use crate::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
        use crate::command::instance::{
            feeds::TabCommandFeeds,
            frontend::{DialogChannels, InstanceCommandFrontend},
        };
        use crate::engine::agent_runtime::{execution::StuckEvent, frontend::AgentIo};

        let (request_tx, _request_rx) = std::sync::mpsc::channel();
        let (_response_tx, response_rx) = std::sync::mpsc::channel();
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let frontend = InstanceCommandFrontend::new(
            parsed_input::parse("exec workflow --yolo w.toml", CommandCatalogue::get()).unwrap(),
            DialogChannels::new(request_tx, response_rx),
            AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        );
        let shared = SharedWorkflowFrontend::new(Box::new(frontend));
        let (_wait_tx, mut wait_rx) = tokio::sync::oneshot::channel::<LeaderExit>();
        let (stuck_tx, mut stuck_rx) = tokio::sync::broadcast::channel(64);
        let (_engine_tx, mut engine_rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut reports = LeaderReportWatch::new(None);
        reports.response(problem(ProgramState::Working).as_ref(), false);
        let done = problem(ProgramState::Done);
        assert_eq!(
            reports.response(done.as_ref(), false),
            ReportedResponse::Countdown(CountdownKind::AgentDone)
        );
        let feeder = tokio::spawn(async move {
            // Paused clock: a report every 50 ms of virtual time.
            let mut every = tokio::time::interval(Duration::from_millis(50));
            loop {
                every.tick().await;
                if stuck_tx.send(StuckEvent::Reported(done.clone())).is_err() {
                    break;
                }
            }
        });
        let total = countdown_duration(CountdownKind::AgentDone);
        let started = tokio::time::Instant::now();
        let outcome = tokio::time::timeout(
            total * 4,
            run_leader_yolo_countdown(
                &shared,
                &mut wait_rx,
                &mut stuck_rx,
                &mut engine_rx,
                &cancel,
                "leader",
                CountdownKind::AgentDone,
                &mut reports,
                false,
            ),
        )
        .await
        .expect("the countdown must end at its deadline despite frequent reports");
        feeder.abort();
        assert!(matches!(outcome, LeaderCountdownOutcome::Advance));
        assert!(started.elapsed() >= total, "{:?}", started.elapsed());
        assert!(
            started.elapsed() <= total + Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn an_advance_fails_a_reported_problem_but_never_a_silence() {
        let reason = reported_failure_reason(problem(ProgramState::Blocked).as_ref().unwrap());
        let mut reported = problem(ProgramState::Blocked);
        assert_eq!(
            after_leader_countdown(
                BLOCKED,
                LeaderCountdownOutcome::Advance,
                false,
                &mut reported
            ),
            AfterLeaderCountdown::Stop(LeaderDriveOutcome::Failed(reason))
        );
        // A problem reported earlier does not turn a silence advance into a failure.
        assert_eq!(
            after_leader_countdown(
                SILENCE,
                LeaderCountdownOutcome::Advance,
                false,
                &mut reported
            ),
            AfterLeaderCountdown::Stop(LeaderDriveOutcome::Advanced)
        );
        let mut none = None;
        assert_eq!(
            after_leader_countdown(DONE, LeaderCountdownOutcome::Advance, false, &mut none),
            AfterLeaderCountdown::Stop(LeaderDriveOutcome::Advanced)
        );
    }

    #[test]
    fn a_cancel_racing_the_countdown_stops_the_leader_whatever_the_countdown_said() {
        for countdown in [
            LeaderCountdownOutcome::Advance,
            LeaderCountdownOutcome::Completed(Ok(0)),
            LeaderCountdownOutcome::Recovered,
            LeaderCountdownOutcome::Dismissed,
            LeaderCountdownOutcome::Superseded(None),
            LeaderCountdownOutcome::ShowControlBoard,
        ] {
            for cause in [ERROR, SILENCE] {
                let mut reported = problem(ProgramState::Error);
                assert_eq!(
                    after_leader_countdown(cause, countdown.clone(), true, &mut reported),
                    AfterLeaderCountdown::Stop(LeaderDriveOutcome::Cancelled)
                );
                assert!(
                    reported.is_some(),
                    "a cancel never clears the reported problem"
                );
            }
        }
    }

    #[test]
    fn only_recovering_from_a_reported_error_clears_it() {
        let mut reported = problem(ProgramState::Error);
        assert_eq!(
            after_leader_countdown(
                ERROR,
                LeaderCountdownOutcome::Recovered,
                false,
                &mut reported
            ),
            AfterLeaderCountdown::Continue
        );
        assert_eq!(reported, None);

        for cause in [BLOCKED, SILENCE] {
            let mut reported = problem(ProgramState::Blocked);
            assert_eq!(
                after_leader_countdown(
                    cause,
                    LeaderCountdownOutcome::Recovered,
                    false,
                    &mut reported
                ),
                AfterLeaderCountdown::Continue
            );
            assert!(reported.is_some());
        }
    }

    #[test]
    fn the_other_outcomes_mean_the_same_for_either_cause() {
        for cause in [BLOCKED, SILENCE] {
            let mut reported = None;
            let mut after =
                |countdown| after_leader_countdown(cause, countdown, false, &mut reported);
            assert_eq!(
                after(LeaderCountdownOutcome::Completed(Ok(3))),
                AfterLeaderCountdown::Exited(Ok(3))
            );
            assert_eq!(
                after(LeaderCountdownOutcome::Dismissed),
                AfterLeaderCountdown::Continue
            );
            assert_eq!(
                after(LeaderCountdownOutcome::Cancelled),
                AfterLeaderCountdown::Stop(LeaderDriveOutcome::Cancelled)
            );
            assert_eq!(
                after(LeaderCountdownOutcome::ShowControlBoard),
                AfterLeaderCountdown::ControlBoard
            );
            assert_eq!(
                after(LeaderCountdownOutcome::Superseded(problem(
                    ProgramState::Done
                ))),
                AfterLeaderCountdown::Report(problem(ProgramState::Done))
            );
        }
    }
}

#[cfg(test)]
mod leader_board_tests {
    use super::*;
    use crate::engine::error::EngineError;

    #[test]
    fn ctrl_c_at_the_leader_board_aborts_the_run_with_exit_130() {
        // The CLI board answers Ctrl-C with `Aborted`, which crosses the
        // engine as a caller error.
        let error = leader_board_outcome(Err(EngineError::from(CommandError::Aborted)))
            .expect_err("Ctrl-C must not read as Esc");
        assert!(matches!(error, CommandError::Aborted), "{error:?}");
        assert_eq!(error.exit_code(), 130);
    }

    #[test]
    fn a_failed_board_read_propagates_instead_of_keeping_the_leader() {
        let error = leader_board_outcome(Err(EngineError::from(CommandError::Other(
            "stdin closed".into(),
        ))))
        .expect_err("a failed read is not a dismissal");
        assert!(error.to_string().contains("stdin closed"), "{error}");
    }

    #[test]
    fn the_board_choices_keep_their_meaning() {
        let outcome = |action| leader_board_outcome(Ok(action)).unwrap();
        assert_eq!(outcome(NextAction::Dismiss), None);
        assert_eq!(
            outcome(NextAction::LaunchNext),
            Some(LeaderDriveOutcome::AdvancedByUser)
        );
        assert_eq!(
            outcome(NextAction::RestartCurrentStep),
            Some(LeaderDriveOutcome::Restart)
        );
        assert_eq!(outcome(NextAction::Pause), Some(LeaderDriveOutcome::Paused));
        assert_eq!(
            outcome(NextAction::Abort),
            Some(LeaderDriveOutcome::Aborted)
        );
    }
}
