//! `impl Command for ExecWorkflowCommand` — argument handling, preflight,
//! worktree setup (shared with the dynamic runner), and the handover to
//! `execute_prepared`.
//!
//! Split out of `commands/exec_workflow.rs` by WI 0114 F-51. A child module
//! of `exec_workflow`, so it reaches that module's private items unchanged.

use super::*;
use crate::command::commands::worktree_lifecycle::{
    PrimaryWorktree, ProjectWorktreePlan, ProjectWorktreeSet, WorktreeName,
};

// ─── Command impl ─────────────────────────────────────────────────────────────

#[async_trait]
impl Command for ExecWorkflowCommand {
    type Frontend = Box<dyn ExecWorkflowCommandFrontend>;
    type Outcome = ExecWorkflowOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        if self.output_dir.is_some() && !self.engines.runtime.capabilities().arbitrary_host_mounts {
            frontend.write_message(UserMessage { level: MessageLevel::Warning, text: "Persistent command outputs are unavailable on this runtime; /awman/output is not mounted.".into() });
        }
        // Early flag validation (Layer 2) — runs before any IO for both the
        // dynamic and non-dynamic paths. Surfaces an error message and aborts.
        validate_dynamic_flags(&self.flags, self.session.inline_work_item().is_some())
            .or_report(&mut *frontend, "")?;
        // Read-only workspace (WI 0152), command level: refused with
        // --dynamic or on a runtime that cannot enforce it, before any IO.
        // The per-step field is checked once the workflow file is loaded.
        let command_access = self.access();
        crate::command::commands::workspace_access::check_workflow_flags(
            self.workspace_access,
            self.flags.dynamic,
        )
        .and_then(|()| {
            crate::command::commands::workspace_access::preflight_workspace_access(
                command_access,
                self.flags.allow_docker,
                self.engines.runtime.as_ref(),
            )
        })
        .or_report(&mut *frontend, "")?;
        if self.workspace_access.is_read_only() {
            frontend.report_workspace_access(self.workspace_access, None);
        }

        let resolver = crate::command::work_item::WorkItemResolver::new(
            self.session.clone(),
            Arc::clone(&self.engines.git_engine),
        );
        let check_only = self.flags.prerequisites.check_only || self.flags.non_interactive;
        let discovery = resolver
            .discover_for_workflow(self.flags.work_item.as_deref(), check_only, &mut *frontend)
            .await?;
        let discovery = match discovery {
            crate::command::work_item::WorkItemDiscovery::Ambiguous {
                reference,
                candidates,
                unavailable,
            } if check_only || !frontend.can_ask_prerequisites() => {
                return Err(crate::command::work_item::refuse_ambiguous_work_item(
                    &reference,
                    &resolver.project_name(),
                    &candidates,
                    unavailable,
                    &mut *frontend,
                ));
            }
            discovery => discovery,
        };

        // Dynamic mode: a leader agent designs the workflow, then it executes.
        if self.flags.dynamic {
            return self.run_dynamic(frontend, discovery).await;
        }
        let mut frontend = SharedWorkflowFrontend::new(frontend);

        // Non-dynamic: the positional path is required.
        let workflow_arg = match &self.flags.workflow {
            Some(p) => p.clone(),
            None => {
                let err =
                    CommandError::missing_required_argument(&["exec", "workflow"], "workflow");
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: "exec workflow: missing required argument 'workflow'".into(),
                });
                return Err(err);
            }
        };

        let workflow_path = frontend.with(|frontend| {
            crate::command::commands::workflow_prerequisites::resolve_workflow_file(
                &self.session,
                &workflow_arg,
                self.flags.prerequisites.check_only || self.flags.non_interactive,
                frontend,
            )
        })?;
        let workflow = Workflow::load(&workflow_path)
            .map_err(|e| CommandError::Other(format!("loading workflow: {e}")))
            .or_report(&mut frontend, "")?;

        // The complete workflow scope, collected once: what the trust review
        // reviews, what an ambiguous work item's choice summarizes, and what
        // the prerequisite step prepares.
        let preflight =
            crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::for_workflow(
                &workflow,
                &self.session,
                &self.flags,
            )
            .or_report(&mut frontend, "")?;

        // Custom agent definitions are reviewed once per distinct agent
        // before anything resolves them (admission included).
        let image_agents = preflight.image_agents()?;
        frontend
            .with(|frontend| {
                crate::command::commands::agent_trust::ensure_workflow_agents_trusted(
                    &self.session,
                    &image_agents,
                    frontend,
                )
            })
            .or_report(&mut frontend, "")?;

        // Admission: every refusal this workflow can meet (runtime, settings
        // profiles, a named project's selectors, scopes and plan, mount
        // access, transport, every agent's modes), before prerequisites,
        // mount scope, worktrees, images or any step.
        let launch_agents = workflow_launch_agents(
            &frontend
                .with(|frontend| {
                    crate::command::commands::workflow_admission::WorkflowAdmission::new(
                        &self.session,
                        &self.flags,
                        &self.engines,
                        self.settings_profile.as_ref(),
                        self.profile_owner,
                        command_access,
                    )?
                    .check(&workflow, frontend)
                })
                .or_report(&mut frontend, "")?,
        );

        let (frozen_work_item, reviewed) =
            frontend.with(|f| self.review_work_item(&preflight, discovery, f))?;
        let work_item = frozen_work_item.as_ref().map(|f| f.item.clone());

        // Named projects isolate every writable Git binding (§12.2). The set
        // is planned (a writable plain-directory binding is refused) and the
        // run leased before prerequisites prepare anything.
        let named_project = self.session.project_membership().is_some();
        let plan_access = project_plan_access(command_access, self.flags.plan);
        let isolate = self.flags.worktree && !self.session.session_type().is_remote();
        let project_worktrees = self
            .plan_project_worktrees(
                isolate,
                &WorktreeLifecycle::name_for(work_item.as_ref(), &workflow_path),
                plan_access,
            )
            .and_then(|plan| plan.map(ProjectWorktreePlan::lease).transpose())
            .or_report(&mut frontend, "")?;

        let prerequisites = match self
            .start_prerequisites(
                &preflight,
                frozen_work_item.as_ref(),
                reviewed,
                crate::engine::workflow::workflow_name_for(&workflow),
                &frontend,
            )
            .await?
        {
            PrerequisiteStart::Run(prepared) => prepared,
            PrerequisiteStart::CheckOnly(outcome) => return Ok(outcome),
        };

        // One vendor deprecation warning at most: `--agent` first, then the
        // agents admission resolved for this workflow.
        let deprecated = self
            .flags
            .agent
            .iter()
            .cloned()
            .chain(launch_agents.iter().map(|a| a.as_str().to_owned()));
        for agent in deprecated {
            if frontend.with(|frontend| emit_deprecation_warning(&agent, frontend)) {
                break;
            }
        }

        // Emit deprecation warnings for legacy config fields.
        frontend.with(|frontend| LaunchPolicy::for_session(&self.session).warn_config(frontend));

        if self.flags.yolo && self.flags.worktree {
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: "--yolo implies --worktree. Running in isolated worktree.".into(),
            });
        }

        // Warn (don't error) when context(workflow) appears in a setup or
        // teardown step's overlays — workflow step progression state is not
        // available during those phases, so the dynamic prompt fields will
        // be empty.
        frontend.with(|frontend| warn_context_workflow_in_phase(&workflow, frontend));

        // 2. Resolve mount scope — confirm with the user when cwd differs from git root.
        let cwd = self.session.working_dir().to_path_buf();
        let git_root_for_scope = self.session.git_root().to_path_buf();
        // A named project's scope was decided per binding when it was
        // created; its mounts come from the launch plan, never a mount scope.
        let mount_path = if named_project {
            cwd.clone()
        } else {
            frontend
                .with(|frontend| MountScope::resolve(&cwd, &git_root_for_scope, frontend))
                .map(crate::command::commands::mount_scope::MountRoot::into_path)
                .or_report(&mut frontend, "mount scope resolution failed: ")?
        };

        // Keep the frozen input alive through steps, teardown and cancellation.
        // Named projects stage local items too, independently of worktree HEAD.
        let prepared_input = frozen_work_item
            .as_ref()
            .map(|item| {
                crate::command::work_item::prepare_frozen_work_item_input(item, &self.session)
            })
            .transpose()?;
        let work_item_context = prepared_input.as_ref().map(|input| input.context.clone());
        let work_item_overlay = prepared_input
            .as_ref()
            .and_then(|input| input.overlay.clone());
        // 4. Worktree prepare (if --worktree is set).
        // When a worktree is used, capture its path so the session below is
        // rooted at the worktree checkout rather than the main repo.
        if self.flags.worktree && self.session.session_type().is_remote() {
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: "Skipping worktree creation for remote session — repo is already isolated."
                    .into(),
            });
        }
        // Set once the worktree branch below has asked the resume question, so
        // `execute_prepared` does not ask it a second time (WI-0115 §2). A run
        // without a worktree creates nothing before `execute_prepared`, so it
        // is left to ask there.
        let mut state_resume_settled = false;
        let mut resumed_run = false;
        let lifecycle = self
            .run_lifecycle(
                isolate,
                project_worktrees
                    .as_ref()
                    .map(ProjectWorktreeSet::primary_lifecycle),
                &WorktreeLifecycle::name_for(work_item.as_ref(), &workflow_path),
            )
            .or_report(&mut frontend, "failed to create worktree: ")?;
        if let Some(lifecycle) = &lifecycle {
            // 4a. Ask the resume question *before* the worktree is prepared
            //     (WI-0115 §2), the same way the dynamic path asks before its
            //     leader phase. Cancelling is only a true cancellation if
            //     nothing has been created yet, and a resume that recreated
            //     the worktree first would delete the very state it resumes.
            let state_root = self.workflow_state_root_for(lifecycle.worktree_path());
            let store =
                crate::data::workflow_state_store::WorkflowStateStore::at_git_root(state_root);
            let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
            let offer_resume = frontend.with(|frontend| {
                lifecycle.should_offer_resume(frontend, self.flags.on_existing_worktree)
            })?;
            if offer_resume {
                match frontend.with(|frontend| {
                    offer_state_resume(
                        &store,
                        &workflow,
                        &workflow_name,
                        work_item_context.as_ref(),
                        Some(lifecycle.worktree_path()),
                        frontend,
                    )
                })? {
                    StateResumeOutcome::Cancelled => {
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: "exec workflow: cancelled; nothing was created or changed."
                                .to_string(),
                        });
                        return Ok(ExecWorkflowOutcome {
                            prerequisites: None,
                            workflow: workflow_name,
                            exit_code: None,
                            worktree_used: false,
                        });
                    }
                    StateResumeOutcome::Proceed { resumed } => resumed_run = resumed,
                }
            }
            state_resume_settled = true;
        }
        // The worktrees, and the run's one immutable project plan over them.
        let run = self
            .prepare_run_worktrees(
                &mut frontend,
                lifecycle,
                project_worktrees,
                resumed_run,
                plan_access,
                &launch_agents,
            )
            .await?;

        // 4b. Override mount path when a worktree is active so setup/teardown
        // containers bind to the worktree checkout, not the main repo.
        let mount_path = run.path.clone().unwrap_or(mount_path);

        // 5. Parse CLI overlay specs early so errors surface before PTY is activated.
        let cli_typed = parse_cli_overlays(&self.session, &self.flags.overlay)
            .or_report(&mut frontend, "invalid overlay spec: ")?;

        let prepared = PreparedRun {
            invocation_id: None,
            workflow,
            workflow_path,
            work_item_context,
            work_item_overlay,
            cli_typed,
            mount_path,
            worktree_path: run.path,
            worktree_lifecycle: run.lifecycle,
            worktree_git_mount: run.git_mount,
            git_root_for_scope,
            cwd,
            original_session: self.session.clone(),
            skip_state_resume_prompt: state_resume_settled,
            agent_authored: false,
            prerequisites,
            project: run.project,
        };
        self.execute_prepared(&self.flags, prepared, frontend).await
    }
}

/// A run's prepared worktrees: what its containers mount.
pub(crate) struct RunWorktrees {
    /// The primary worktree's lifecycle, kept for finalization.
    pub(crate) lifecycle: Option<WorktreeLifecycle>,
    /// The primary worktree checkout.
    pub(crate) path: Option<PathBuf>,
    /// A Default run's linked worktree points at its repository's common Git
    /// directory, which every container mounts.
    pub(crate) git_mount: Option<crate::engine::container::options::OverlaySpec>,
    /// A named project's run over its prepared checkouts.
    pub(crate) project: Option<ProjectRun>,
}

impl ExecWorkflowCommand {
    /// A named project's worktree plan, decided without side effects: every
    /// writable Git binding gets its own worktree, and a writable
    /// plain-directory binding is refused. `None` for a Default session, a
    /// run without isolation, or `--check-prerequisites`.
    pub(crate) fn plan_project_worktrees(
        &self,
        isolate: bool,
        name: &WorktreeName,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Result<Option<ProjectWorktreePlan>, CommandError> {
        if self.session.project_membership().is_none()
            || !isolate
            || self.flags.prerequisites.check_only
        {
            return Ok(None);
        }
        let pin = self
            .session
            .project()
            .ok_or(CommandError::ProjectPlanMissing)?;
        ProjectWorktreePlan::new(
            Arc::clone(&self.engines.git_engine),
            pin,
            uuid::Uuid::new_v4(),
            &name.in_project(&pin.dir_name),
            access,
        )
        .map(Some)
    }

    /// The primary worktree a run isolates into, before anything is created:
    /// a named project's primary binding (`None` when its plan isolates
    /// nothing), else the session's repository.
    pub(crate) fn run_lifecycle(
        &self,
        isolate: bool,
        project_primary: Option<Option<WorktreeLifecycle>>,
        name: &WorktreeName,
    ) -> Result<Option<WorktreeLifecycle>, CommandError> {
        if !isolate || self.flags.prerequisites.check_only {
            return Ok(None);
        }
        match project_primary {
            Some(primary) => Ok(primary),
            None if self.session.project_membership().is_some() => Ok(None),
            None => WorktreeLifecycle::open(
                Arc::clone(&self.engines.git_engine),
                self.session.git_root().to_path_buf(),
                name,
            )
            .map(Some),
        }
    }

    /// Prepare the run's primary worktree (after the resume question) and
    /// every secondary binding, then open the named project's run over the
    /// prepared checkouts for `agents`. Until a container starts, the
    /// project run's prelaunch guard owns what this attempt created: any
    /// failure, cancellation or early return removes only the clean, unused
    /// worktrees it added and names the rest.
    pub(crate) async fn prepare_run_worktrees(
        &self,
        frontend: &mut SharedWorkflowFrontend,
        lifecycle: Option<WorktreeLifecycle>,
        mut project_worktrees: Option<ProjectWorktreeSet>,
        resumed: bool,
        plan_access: crate::data::workspace::WorkspaceAccess,
        agents: &[crate::data::session::AgentName],
    ) -> Result<RunWorktrees, CommandError> {
        let mut prelaunch = None;
        let mut git_mount = None;
        let (lifecycle, path) = match lifecycle {
            Some(lifecycle) => {
                let lifecycle = frontend
                    .review_sources_for_primary(&mut project_worktrees, lifecycle)
                    .await?;
                let primary_existed = lifecycle.worktree_path().exists();
                let (lifecycle, path) = frontend
                    .prepare_worktree(
                        lifecycle,
                        // An accepted resume is an answer to the
                        // existing-worktree question: the saved run lives in
                        // that worktree, and recreating it would throw away
                        // both the commits and the state just rewound. An
                        // explicit `--on-existing-worktree` still wins.
                        existing_worktree_choice(self.flags.on_existing_worktree, resumed),
                    )
                    .await
                    .or_report(frontend, "worktree prepare failed: ")?;
                match project_worktrees.as_mut() {
                    Some(set) => {
                        let primary = PrimaryWorktree {
                            path: path.clone(),
                            reused: primary_existed,
                            branch: Some(lifecycle.branch().to_string()),
                            created: lifecycle.created_worktree().cloned(),
                            resumed,
                        };
                        let (_, mut guard) = frontend
                            .with(|frontend| set.after_primary_guarded(primary, frontend))
                            .or_report(frontend, "project worktree prepare failed: ")?;
                        guard.report_to(frontend.prelaunch_reporter());
                        prelaunch = Some(guard);
                    }
                    // Without this, the worktree's `.git` pointer file names
                    // a host path that does not exist inside a container.
                    None => {
                        git_mount = worktree_git_overlay(
                            &self.engines.git_engine,
                            lifecycle.git_root(),
                            &path,
                        )?
                    }
                }
                (Some(lifecycle), Some(path))
            }
            None => (None, None),
        };
        let project = ProjectRun::open(
            &self.engines,
            &self.session,
            plan_access,
            agents,
            project_worktrees,
            prelaunch,
        )
        .or_report(frontend, "")?;
        Ok(RunWorktrees {
            lifecycle,
            path,
            git_mount,
            project,
        })
    }
}

/// Settle the existing-worktree question for a run: an explicit
/// `--on-existing-worktree` value wins; otherwise an accepted workflow/dynamic
/// resume is passed on as `ResumeAccepted` (the host decides whether that
/// implies `Resume`); otherwise the host asks.
pub(crate) fn existing_worktree_choice(
    flag: Option<crate::command::commands::worktree_lifecycle::ExistingWorktreeDecision>,
    resume_accepted: bool,
) -> crate::command::commands::worktree_lifecycle::ExistingWorktreeChoice {
    use crate::command::commands::worktree_lifecycle::ExistingWorktreeChoice;
    match (flag, resume_accepted) {
        (Some(d), _) => ExistingWorktreeChoice::Explicit(d),
        (None, true) => ExistingWorktreeChoice::ResumeAccepted,
        (None, false) => ExistingWorktreeChoice::Ask,
    }
}

/// Report-then-return for `exec workflow`'s refusals: a failure is shown as
/// one `exec workflow: {stage}{error}` error message and handed back for `?`.
trait OrReport<T> {
    /// `stage` names what failed (`"worktree prepare failed: "`), or is empty
    /// for an error that names itself.
    fn or_report<S: UserMessageSink + ?Sized>(
        self,
        sink: &mut S,
        stage: &str,
    ) -> Result<T, CommandError>;
}

impl<T> OrReport<T> for Result<T, CommandError> {
    fn or_report<S: UserMessageSink + ?Sized>(
        self,
        sink: &mut S,
        stage: &str,
    ) -> Result<T, CommandError> {
        self.map_err(|e| {
            sink.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {stage}{e}"),
            });
            e
        })
    }
}
