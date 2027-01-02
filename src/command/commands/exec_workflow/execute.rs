//! `impl Command for ExecWorkflowCommand` — argument handling, preflight,
//! worktree setup (shared with the dynamic runner), and the handover to
//! `execute_prepared`.
//!
//! Split out of `commands/exec_workflow.rs` by WI 0114 F-51. A child module
//! of `exec_workflow`, so it reaches that module's private items unchanged.

use super::*;
use crate::command::commands::worktree_lifecycle::{ProjectWorktreePlan, ProjectWorktreeSet};

// ─── Command impl ─────────────────────────────────────────────────────────────

#[async_trait]
impl Command for ExecWorkflowCommand {
    type Frontend = Box<dyn ExecWorkflowCommandFrontend>;
    type Outcome = ExecWorkflowOutcome;

    async fn run_with_frontend(
        mut self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        if let Some(answers) = &self.preset_answers {
            frontend.configure_preset_answers(answers)?;
        }
        if frontend.continues_own_worktree() {
            self.flags.on_existing_worktree = None;
        }
        let collected = self.session.collected_overlays_from(
            LaunchPolicy::parse_overlay_flags(&self.flags.overlay)?,
            self.flags.overlay_source,
            None,
            None,
        )?;
        self.flags.allow_docker = collected.docker.effective();
        crate::command::commands::launch_policy::report_docker_requests(
            &collected.docker,
            frontend.as_mut(),
        );
        // Early flag validation (Layer 2) — runs before any IO for both the
        // dynamic and non-dynamic paths. Surfaces an error message and aborts.
        validate_dynamic_flags(&self.flags, self.session.inline_work_item().is_some())
            .or_report(&mut *frontend, "")?;
        // Read-only workspace (WI 0152), command level: refused with
        // --dynamic or on a runtime that cannot enforce it, before any IO.
        // The per-step field is checked once the workflow file is loaded.
        // The access reported is the one the run gets (a read-only lease
        // engine narrows it), from the one mount-access step.
        let command_access = crate::command::commands::workspace_access::check_workflow_flags(
            self.workspace_access,
            self.flags.dynamic,
        )
        .and_then(|()| {
            crate::command::commands::workspace_access::admit_workspace_access(
                self.workspace_access,
                self.flags.allow_docker,
                &self.engines.agent_engine,
            )
        })
        .or_report(&mut *frontend, "")?;
        if command_access.is_read_only() {
            frontend.report_workspace_access(command_access, None);
        }

        if let Some(inputs) = self.leader_inputs.take() {
            return Box::pin(self.run_supplied_leader(
                inputs,
                SharedWorkflowFrontend::new(frontend),
                command_access,
            ))
            .await;
        }

        let resolver = crate::command::work_item::WorkItemResolver::new(
            self.session.clone(),
            Arc::clone(&self.engines.git_engine),
        );
        let check_only = self.flags.prerequisites.check_only || self.unattended(frontend.as_ref());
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

        // Keep the two large preparation futures separate. A dynamic leader
        // and its generated run must never carry the static run's frame too.
        if self.flags.dynamic {
            Box::pin(self.run_dynamic(frontend, discovery)).await
        } else {
            Box::pin(self.run_static(
                SharedWorkflowFrontend::new(frontend),
                discovery,
                command_access,
                None,
            ))
            .await
        }
    }
}

impl ExecWorkflowCommand {
    pub(super) async fn run_static(
        mut self,
        mut frontend: SharedWorkflowFrontend,
        discovery: crate::command::work_item::WorkItemDiscovery,
        command_access: crate::data::workspace::WorkspaceAccess,
        generated_invocation: Option<uuid::Uuid>,
    ) -> Result<ExecWorkflowOutcome, CommandError> {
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
                self.flags.prerequisites.check_only || self.unattended(frontend),
                frontend,
            )
        })?;
        // A caller that admitted this run's workflow (a squad run's
        // evaluator) hands it over as it admitted it: the file only names
        // the run's worktree and state and is never read again. Anything
        // else reads the file, off the executor.
        let (workflow, caller) = match self.caller_admission.take().map(|caller| *caller) {
            Some(CallerAdmission {
                workflow,
                agents,
                images_prepared,
            }) => (workflow, Some((agents, images_prepared))),
            None => {
                let path = workflow_path.clone();
                let workflow =
                    crate::command::launch::off_executor(move || Ok(Workflow::load(&path)?))
                        .await
                        .or_report(&mut frontend, "loading workflow: ")?;
                (workflow, None)
            }
        };

        // What this invocation admits every agent against (its flags,
        // `--overlay`s, settings profile and access).
        let admission = self
            .admission(&self.flags, command_access)
            .or_report(&mut frontend, "")?;
        // The complete workflow scope, collected once: what the trust review
        // reviews, what an ambiguous work item's choice summarizes, and what
        // the prerequisite step prepares.
        let launched = admission.launched(&workflow).or_report(&mut frontend, "")?;
        let mut preflight =
            crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::for_workflow(
                &workflow,
                &launched,
                &self.session,
                admission.default_agent(),
            );
        preflight.prepared_image_agents = self.prepared_image_agents.clone();

        // The naming policy is validated before any question or persistent
        // approval, and only when this run will create checkouts: a broken
        // naming setting must not refuse a run that names nothing.
        let naming_policy = if self.flags.worktree && !self.session.session_type().is_remote() {
            Some(
                self.session
                    .effective_config()
                    .worktree_naming_policy()
                    .map_err(|e| CommandError::Other(e.to_string()))
                    .or_report(&mut frontend, "")?,
            )
        } else {
            None
        };

        // Trust is checked without writing. A new approval is a persistent
        // side effect, so defer it (and resolution) until names are accepted.
        let mut trust = self.workflow_trust_checks(&preflight)?;
        let defer = self.flags.worktree && !trust.is_empty();
        let admit = async |frontend: &mut SharedWorkflowFrontend| {
            // Admission: every refusal this workflow can meet (runtime, settings
            // profiles, a named project's selectors, scopes and plan, mount
            // access, transport, every agent's modes), before any question that
            // follows, prerequisites, worktrees, images or any step. The agents'
            // definitions are read off the executor first. A caller's workflow
            // was admitted by its caller, through this command's own admission
            // ([`ExecWorkflowCommand::run_admission`]), and is not admitted twice.
            let (admitted, images_prepared) = match &caller {
                Some(caller) => caller.clone(),
                None => {
                    let mut definitions = admission
                        .launched_definitions(&launched)
                        .await
                        .or_report(frontend, "")?;
                    let admitted = frontend
                        .with(|frontend| {
                            admission.check(&workflow, &launched, &mut definitions, frontend)
                        })
                        .or_report(frontend, "")?;
                    admission
                        .check_host_settings(&admitted)
                        .await
                        .or_report(frontend, "")?;
                    (admitted, false)
                }
            };

            Ok::<_, CommandError>((admitted, images_prepared))
        };
        let admitted = if defer {
            None
        } else {
            self.approve_workflow_agents(std::mem::take(&mut trust), &frontend)?;
            Some(admit(&mut frontend).await?)
        };

        let (frozen_work_item, reviewed) =
            frontend.with(|f| self.review_work_item(&preflight, discovery, f))?;
        let work_item = frozen_work_item.as_ref().map(|f| f.item.clone());

        // The questions, before anything is created or owned: the mount
        // scope, then the existing worktree and the resume.
        let named_project = self.session.project_membership().is_some();
        let check_only = self.flags.prerequisites.check_only;
        let cwd = self.session.working_dir().to_path_buf();
        let git_root_for_scope = self.session.git_root().to_path_buf();
        // A named project's scope was decided per binding when it was
        // created; its mounts come from the launch plan, never a mount scope.
        let mount_path = if named_project || check_only {
            cwd.clone()
        } else {
            frontend
                .with(|frontend| MountScope::resolve(&cwd, &git_root_for_scope, frontend))
                .map(crate::command::commands::mount_scope::MountRoot::into_path)
                .or_report(&mut frontend, "mount scope resolution failed: ")?
        };

        // Named projects isolate every writable Git binding (§12.2). The set
        // is planned without side effects (a writable plain-directory binding
        // is refused) and leased only after the questions below.
        let plan_access = admission.access().plan();
        let isolate = self.flags.worktree && !self.session.session_type().is_remote();
        // Without isolation no checkout is planned, so the default is unused.
        let worktree_name = super::super::checkout_naming::CheckoutNameInputs::workflow(
            work_item.as_ref(),
            &workflow_path,
            naming_policy.unwrap_or_default(),
        );
        let mut project_worktrees = self
            .plan_project_worktrees(isolate, &worktree_name, plan_access)
            .or_report(&mut frontend, "")?;
        let mut default_lifecycle = self
            .default_lifecycle(isolate, &worktree_name)
            .or_report(&mut frontend, "failed to create worktree: ")?;
        let primary = project_worktrees
            .as_ref()
            .and_then(ProjectWorktreePlan::primary)
            .or(default_lifecycle.as_ref());

        // What the resume question and the saved state are keyed on. The
        // input itself is staged once the run is admitted and owns its
        // worktrees, below; `--check-prerequisites` stages nothing.
        let work_item_context = frozen_work_item
            .as_ref()
            .map(|item| crate::command::work_item::frozen_work_item_context(item, &self.session))
            .transpose()?;

        // C: the initial review, with every repository's branch/worktree
        // names when this interactive run creates checkouts (WI 0172). Read
        // only: nothing is owned, granted, prepared or created before the
        // user accepts it.
        let mut naming = self.naming_draft(
            project_worktrees.as_ref(),
            default_lifecycle.as_ref(),
            &frontend,
        );
        let accepted = match self
            .review_prerequisites(
                &preflight,
                frozen_work_item.as_ref(),
                reviewed,
                naming.as_mut(),
                crate::engine::workflow::workflow_name_for(&workflow),
                &frontend,
            )
            .await?
        {
            PrerequisiteReview::Accepted(accepted) => *accepted,
            PrerequisiteReview::CheckOnly(outcome) => return Ok(outcome),
        };
        // Resume can rewrite or delete saved state: defer it until names are accepted.
        // Set once the resume question below was asked, so `execute_prepared`
        // does not ask it a second time (WI-0115 §2). A run without a worktree
        // creates nothing before `execute_prepared`, so it is left to ask there.
        let mut state_resume_settled = false;
        let mut resumed_run = false;
        if let Some(primary) = primary.filter(|_| !check_only && generated_invocation.is_none()) {
            // Asked *before* the worktree is prepared, the same way the
            // dynamic path asks before its leader phase: a resume that
            // recreated the worktree first would delete the very state it
            // resumes.
            let state_root = self.workflow_state_root_for(primary.worktree_path());
            let store =
                crate::data::workflow_state_store::WorkflowStateStore::at_git_root(state_root);
            let workflow_name = crate::engine::workflow::workflow_name_for(&workflow);
            let offer_resume = frontend.with(|frontend| {
                primary.should_offer_resume(frontend, self.flags.on_existing_worktree)
            })?;
            if offer_resume {
                match frontend.with(|frontend| {
                    offer_state_resume(
                        &store,
                        &workflow,
                        &workflow_name,
                        work_item_context.as_ref(),
                        Some(primary.worktree_path()),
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
                            leader_verdict: None,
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

        self.apply_reviewed_names(
            naming.as_ref(),
            project_worktrees.as_mut(),
            default_lifecycle.as_mut(),
        )
        .or_report(&mut frontend, "")?;

        let (admitted, images_prepared) = match admitted {
            Some(admitted) => admitted,
            None => {
                self.approve_workflow_agents(trust, &frontend)?;
                admit(&mut frontend).await?
            }
        };
        let launch_agents = workflow_launch_agents(&admitted);
        preflight.definitions =
            crate::command::commands::workflow_admission::AdmittedDefinitions::of(&admitted);
        // Accepted: own the run, then remediate prerequisites (D).
        let project_worktrees = project_worktrees
            .map(ProjectWorktreePlan::lease)
            .transpose()
            .or_report(&mut frontend, "")?;
        let can_ask = accepted.can_ask;
        let mut prerequisites = self
            .remediate_prerequisites(&preflight, accepted, images_prepared, &frontend)
            .await?;
        // Keep the frozen input alive through steps, teardown and cancellation.
        // Named projects stage local items too, independently of worktree HEAD.
        let prepared_input = frozen_work_item
            .as_ref()
            .map(|item| {
                crate::command::work_item::prepare_frozen_work_item_input(item, &self.session)
            })
            .transpose()?;
        let work_item_overlay = prepared_input
            .as_ref()
            .and_then(|input| input.overlay.clone());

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

        if self.flags.worktree && self.session.session_type().is_remote() {
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: "Skipping worktree creation for remote session — repo is already isolated."
                    .into(),
            });
        }
        // The worktrees, and the run's one immutable project plan over them.
        let run = self
            .prepare_reviewed_worktrees(
                &mut frontend,
                ReviewedWorktrees {
                    default_lifecycle,
                    project_worktrees,
                    naming,
                    isolate,
                    inputs: &worktree_name,
                },
                &mut prerequisites.report,
                resumed_run,
                plan_access,
                &preflight.definitions,
            )
            .await?;

        self.finish_deferred_images(
            &preflight,
            &mut prerequisites,
            can_ask,
            images_prepared,
            &run,
            Some(&workflow),
            &mount_path,
            &frontend,
        )
        .await?;
        // Setup/teardown containers bind to the worktree checkout, not the
        // main repo, when a worktree is active.
        let mount_path = run.path.clone().unwrap_or(mount_path);

        let prepared = PreparedRun {
            invocation_id: generated_invocation,
            workflow,
            workflow_path,
            work_item_context,
            work_item_overlay,
            cli_typed: admission.overlays().to_vec(),
            access: admission.access(),
            definitions: crate::command::commands::workflow_admission::AdmittedDefinitions::of(
                &admitted,
            ),
            mount_path,
            worktree_path: run.path,
            worktree_lifecycle: run.lifecycle,
            worktree_git_mount: run.git_mount,
            git_root_for_scope,
            cwd,
            original_session: self.session.clone(),
            skip_state_resume_prompt: state_resume_settled || generated_invocation.is_some(),
            agent_authored: generated_invocation.is_some(),
            prerequisites,
            project: run.project,
        };
        Box::pin(self.execute_prepared(&self.flags, prepared, frontend)).await
    }
}

/// The reviewed, not yet prepared worktrees of a run, with what is needed
/// to plan them again after an allocation conflict.
pub(crate) struct ReviewedWorktrees<'a> {
    pub(crate) default_lifecycle: Option<WorktreeLifecycle>,
    pub(crate) project_worktrees: Option<ProjectWorktreeSet>,
    /// The accepted draft; `None` when nobody reviewed the names.
    pub(crate) naming: Option<NamingDraft>,
    pub(crate) isolate: bool,
    pub(crate) inputs: &'a super::super::checkout_naming::CheckoutNameInputs,
}

/// A run's prepared worktrees: what its containers mount.
pub(crate) struct RunWorktrees {
    /// The primary worktree's lifecycle, kept for finalization.
    pub(crate) lifecycle: Option<WorktreeLifecycle>,
    /// The primary worktree checkout.
    pub(crate) path: Option<PathBuf>,
    /// A Default run's linked worktree points at its repository's common Git
    /// directory, which every container mounts.
    pub(crate) git_mount: Option<crate::data::git_layout::ProtectedGitMounts>,
    /// A named project's run over its prepared checkouts.
    pub(crate) project: Option<ProjectRun>,
}

impl ExecWorkflowCommand {
    /// The admission a caller that hands this command an admitted workflow
    /// ([`Self::with_caller_admission`]) admits it with: this command's own
    /// flags, settings profiles and access, through the one constructor
    /// ([`Self::admission`]) the command itself uses.
    pub(crate) fn run_admission(
        &self,
    ) -> Result<crate::command::commands::workflow_admission::WorkflowAdmission<'_>, CommandError>
    {
        self.admission(&self.flags, self.access())
    }

    /// The admission every workflow of this invocation is admitted against.
    pub(crate) fn admission<'a>(
        &'a self,
        flags: &'a ExecWorkflowCommandFlags,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Result<crate::command::commands::workflow_admission::WorkflowAdmission<'a>, CommandError>
    {
        crate::command::commands::workflow_admission::WorkflowAdmission::new(
            &self.session,
            flags,
            &self.engines,
            crate::command::commands::workflow_admission::ProfileScope::for_caller(
                self.profile_owner,
                self.settings_profile.as_ref(),
            )?,
            access,
        )
        .map(|admission| {
            admission.with_host_settings(
                &self.host_settings,
                &self.cancel,
                self.preset_answers.is_some(),
            )
        })
    }

    /// A named project's worktree plan, decided without side effects: every
    /// writable Git binding gets its own worktree, and a writable
    /// plain-directory binding is refused. `None` for a Default session, a
    /// run without isolation.
    pub(crate) fn plan_project_worktrees(
        &self,
        isolate: bool,
        name: &super::super::checkout_naming::CheckoutNameInputs,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Result<Option<ProjectWorktreePlan>, CommandError> {
        if self.session.project_membership().is_none() || !isolate {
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
            name,
            access,
        )
        .map(Some)
    }

    /// A Default run's worktree, before anything is created. `None` for a
    /// named project or a run without isolation.
    pub(crate) fn default_lifecycle(
        &self,
        isolate: bool,
        name: &super::super::checkout_naming::CheckoutNameInputs,
    ) -> Result<Option<WorktreeLifecycle>, CommandError> {
        if !isolate || self.session.project_membership().is_some() {
            return Ok(None);
        }
        WorktreeLifecycle::plan(
            Arc::clone(&self.engines.git_engine),
            name.clone()
                .single_repository(self.session.git_root().to_path_buf()),
        )
        .map(Some)
    }

    /// The run's naming draft (WI 0172) when a person can review it and the
    /// run will create at least one new branch or worktree. `None` for
    /// unattended launches, read-only project runs
    /// and runs that only reuse recorded checkouts.
    pub(crate) fn naming_draft(
        &self,
        project: Option<&ProjectWorktreePlan>,
        default: Option<&WorktreeLifecycle>,
        frontend: &SharedWorkflowFrontend,
    ) -> Option<NamingDraft> {
        if !self.flags.prerequisites.check_only && !frontend.with(|f| f.can_ask_prerequisites()) {
            return None;
        }
        let plan = match (project, default) {
            (Some(project), _) => project.naming_plan()?,
            (None, Some(lifecycle)) => lifecycle.naming_plan().clone(),
            (None, None) => return None,
        };
        (self.flags.prerequisites.check_only || plan.creates_checkouts())
            .then(|| NamingDraft::new(plan))
    }

    /// Install the accepted per-binding names (in memory only) and make
    /// their allocation exact: a later collision returns to the review.
    pub(crate) fn apply_reviewed_names(
        &self,
        draft: Option<&NamingDraft>,
        project: Option<&mut ProjectWorktreePlan>,
        default: Option<&mut WorktreeLifecycle>,
    ) -> Result<(), CommandError> {
        let Some(draft) = draft else {
            return Ok(());
        };
        if let Some(project) = project {
            project.apply_naming_plan(draft.plan.clone())?;
            project.set_interactive_allocation();
        } else if let Some(lifecycle) = default {
            lifecycle.apply_naming_plan(draft.plan.clone())?;
            lifecycle.set_interactive_allocation();
        }
        Ok(())
    }

    /// Stage E with correction: prepare the worktrees with the accepted
    /// names; when one was claimed in the meantime, return to the same
    /// review with the draft (and the editor's cursor) retained, then plan,
    /// own and prepare again. Remediation already done is not repeated.
    pub(crate) async fn prepare_reviewed_worktrees(
        &self,
        frontend: &mut SharedWorkflowFrontend,
        worktrees: ReviewedWorktrees<'_>,
        report: &mut crate::data::workflow_prerequisites::WorkflowPrerequisiteReport,
        resumed: bool,
        plan_access: crate::data::workspace::WorkspaceAccess,
        definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
    ) -> Result<RunWorktrees, CommandError> {
        let ReviewedWorktrees {
            mut default_lifecycle,
            mut project_worktrees,
            mut naming,
            isolate,
            inputs,
        } = worktrees;
        loop {
            let result = self
                .prepare_run_worktrees(
                    frontend,
                    default_lifecycle,
                    project_worktrees,
                    resumed,
                    plan_access,
                    definitions,
                )
                .await;
            let (draft, row, field, conflict) = match (result, naming.as_mut()) {
                (
                    Err(CommandError::CheckoutNameConflict {
                        row,
                        field,
                        conflict,
                        ..
                    }),
                    Some(draft),
                ) => (draft, row, field, conflict),
                (result, _) => return result,
            };
            // A recorded (read-only) name cannot be corrected in the editor;
            // returning to the review would leave only Cancel.
            let editable = draft.plan.review().rows.iter().any(|r| {
                r.id == row
                    && match field {
                        crate::data::naming_review::NamingFieldKind::Branch => r.branch.editable,
                        crate::data::naming_review::NamingFieldKind::Worktree => {
                            r.worktree.editable
                        }
                    }
            });
            if !editable {
                return Err(CommandError::Other(format!(
                    "{conflict}; the recorded checkout cannot be recreated under its name. Inspect it (e.g. `git worktree prune`) or open existing work with --worktree/--branch"
                )));
            }
            draft.conflict(&self.engines.git_engine, &row, field, *conflict)?;
            self.review_names_after_conflict(report, draft, frontend)?;
            let mut project = self.plan_project_worktrees(isolate, inputs, plan_access)?;
            let mut default = self.default_lifecycle(isolate, inputs)?;
            self.apply_reviewed_names(Some(draft), project.as_mut(), default.as_mut())?;
            project_worktrees = project
                .map(ProjectWorktreePlan::lease)
                .transpose()
                .or_report(frontend, "")?;
            default_lifecycle = default;
        }
    }

    /// Prepare the run's worktrees (after the resume question): a named
    /// project's whole set, primary first, or a Default run's one worktree;
    /// then open the named project's run over the prepared checkouts for
    /// `agents`. Until a container starts, the project run's prelaunch guard
    /// owns what this attempt created: any failure, cancellation or early
    /// return removes only the clean, unused worktrees it added and names
    /// the rest.
    pub(crate) async fn prepare_run_worktrees(
        &self,
        frontend: &mut SharedWorkflowFrontend,
        default_lifecycle: Option<WorktreeLifecycle>,
        project_worktrees: Option<ProjectWorktreeSet>,
        resumed: bool,
        plan_access: crate::data::workspace::WorkspaceAccess,
        definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
    ) -> Result<RunWorktrees, CommandError> {
        // An accepted resume is an answer to the existing-worktree question:
        // the saved run lives in that worktree, and recreating it would throw
        // away both the commits and the state just rewound. An explicit
        // `--on-existing-worktree` still wins.
        let choice = existing_worktree_choice(self.flags.on_existing_worktree, resumed);
        let mut prelaunch = None;
        let mut git_mount = None;
        let (lifecycle, path, project_worktrees) = match (project_worktrees, default_lifecycle) {
            (Some(set), _) => {
                let (set, prepared) = frontend
                    .prepare_project_worktrees(set, choice, resumed)
                    .await
                    .or_report(frontend, "worktree prepare failed: ")?;
                let path = match prepared {
                    Some((path, mut guard)) => {
                        guard.report_to(frontend.prelaunch_reporter());
                        prelaunch = Some(guard);
                        Some(path)
                    }
                    None => None,
                };
                (set.primary_lifecycle(), path, Some(set))
            }
            (None, Some(lifecycle)) => {
                let (lifecycle, path) = frontend
                    .prepare_worktree(lifecycle, choice)
                    .await
                    .or_report(frontend, "worktree prepare failed: ")?;
                // Without this, the worktree's `.git` pointer file names a
                // host path that does not exist inside a container.
                git_mount =
                    worktree_git_overlay(&self.engines.git_engine, lifecycle.git_root(), &path)?;
                (Some(lifecycle), Some(path), None)
            }
            (None, None) => (None, None, None),
        };
        let project = ProjectRun::open(
            &self.engines,
            &self.session,
            plan_access,
            definitions,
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
            // A late name collision is handled in the review loop. Avoid
            // leaving a fatal error banner after a successful correction.
            if matches!(e, CommandError::CheckoutNameConflict { .. }) {
                return e;
            }
            sink.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {stage}{e}"),
            });
            e
        })
    }
}
