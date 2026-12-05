//! `impl Command for ExecWorkflowCommand` — argument handling, preflight,
//! worktree setup, and the handover to `execute_prepared`.
//!
//! Split out of `commands/exec_workflow.rs` by WI 0114 F-51. A child module
//! of `exec_workflow`, so it reaches that module's private items unchanged.

use super::*;
use crate::command::commands::worktree_lifecycle::PrimaryWorktree;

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
        if let Err(e) =
            validate_dynamic_flags(&self.flags, self.session.inline_work_item().is_some())
        {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {e}"),
            });
            return Err(e);
        }
        // Read-only workspace (WI 0152), command level: refused with
        // --dynamic or on a runtime that cannot enforce it, before any IO.
        // The per-step field is checked once the workflow file is loaded.
        let command_access = crate::command::commands::workspace_access::effective_access(
            self.workspace_access,
            &self.engines.agent_engine,
        );
        if let Err(e) = crate::command::commands::workspace_access::check_workflow_flags(
            self.workspace_access,
            self.flags.dynamic,
        )
        .and_then(|()| {
            crate::command::commands::workspace_access::preflight_workspace_access(
                command_access,
                self.flags.allow_docker,
                self.engines.runtime.as_ref(),
            )
        }) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {e}"),
            });
            return Err(e);
        }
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
        if (check_only || !frontend.can_ask_prerequisites())
            && matches!(
                discovery,
                crate::command::work_item::WorkItemDiscovery::Ambiguous { .. }
            )
        {
            return crate::command::work_item::review_discovered_work_item(
                discovery,
                &resolver.project_name(),
                true,
                self.session.project().is_some(),
                &mut *frontend,
            )
            .map(|_| unreachable!("ambiguous input cannot resolve unattended"));
        }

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
        let workflow = match Workflow::load(&workflow_path) {
            Ok(w) => w,
            Err(e) => {
                let err = CommandError::Other(format!("loading workflow: {e}"));
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("exec workflow: failed to load workflow: {e}"),
                });
                return Err(err);
            }
        };

        if !self.profile_owner
            && (self.settings_profile.is_some()
                || workflow.steps.iter().any(|s| s.settings_profile.is_some()))
        {
            return Err(CommandError::ProfileOwnerRequired);
        }
        // Concurrent steps sharing an agent's settings profile: refused here,
        // before prerequisites, the worktree or any step starts.
        crate::command::commands::workflow_preflight::ProfileScope::for_run(
            &self.session,
            Some(&self.flags),
            self.settings_profile.as_ref(),
        )?
        .check(&workflow)
        .map_err(|e| CommandError::Other(format!("exec workflow: {e}")))?;
        // Read-only workspace (WI 0152), workflow level: one read-only step
        // on a runtime that cannot honour it fails here, before prerequisites,
        // the worktree or setup — not midway through the run.
        if let Err(e) = crate::command::commands::workspace_access::preflight_workflow_access(
            &workflow,
            command_access,
            self.flags.allow_docker,
            self.engines.runtime.as_ref(),
        ) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {e}"),
            });
            return Err(e);
        }
        // Named projects (WI 0045): `repo` selectors and context scopes of
        // every overlay list are checked before prerequisites or a worktree.
        // CLI overlays take part, so `--overlay` cannot reach a repository an
        // entry omits before the final launch check (Default keeps parsing
        // them where it always has).
        let named_project = self.session.project_membership().is_some();
        let early_cli = if named_project {
            match parse_cli_overlays(&self.session, &self.flags.overlay) {
                Ok(cli) => cli,
                Err(e) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: invalid overlay spec: {e}"),
                    });
                    return Err(e);
                }
            }
        } else {
            Vec::new()
        };
        if let Err(e) = preflight_project_workflow(&workflow, &self.session, &early_cli) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {e}"),
            });
            return Err(e);
        }
        if named_project && self.session.session_type().is_remote() {
            return Err(CommandError::ProjectRemoteMissing {
                reason: "named-project workflows run on the daemon that owns the project bindings"
                    .into(),
            });
        }

        // Custom agent definitions are reviewed once per distinct agent
        // before anything resolves them (the preflight below included).
        if let Err(e) = frontend.with(|frontend| {
            ensure_workflow_agents_approved(&workflow, &self.session, &self.flags, frontend)
        }) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {e}"),
            });
            return Err(e);
        }

        // ACP compatibility is a workflow-wide pre-flight check.  Do it
        // before mount scope, worktree preparation, image setup, overlays, or
        // the workflow engine so `fallback: error` cannot leave partial work.
        let launch_modes = match frontend.with(|frontend| {
            validate_workflow_acp_preflight(&workflow, &self.session, &self.flags, frontend)
        }) {
            Ok(modes) => modes,
            Err(e) => return Err(CommandError::from(e)),
        };
        crate::command::commands::workflow_preflight::validate_workflow_modes(
            &workflow,
            &self.session,
            &self.flags,
        )?;
        if let Err(e) = crate::command::commands::workflow_preflight::validate_workflow_runtime(
            Some(&workflow),
            &self.session,
            &self.flags,
            self.engines.runtime.as_ref(),
        ) {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: e.to_string(),
            });
            return Err(e);
        }

        // Native plan (WI 0070) is workflow-wide too: every agent step must
        // deliver --plan on its own route, checked before step 1. Independent
        // of the read-only mount preflight above.
        if let Err(e) = native_mode_steps(&workflow, &self.session, &self.flags, &launch_modes)
            .and_then(|steps| {
                crate::command::commands::workspace_access::preflight_workflow_native_mode(
                    &steps,
                    self.flags.plan,
                    &self.session,
                    if self.engines.runtime.capabilities().kit_declarative {
                        crate::engine::agent::definition::RunParadigm::Sandbox
                    } else {
                        crate::engine::agent::definition::RunParadigm::Container
                    },
                )
            })
        {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec workflow: {e}"),
            });
            return Err(e);
        }

        // Collect the complete workflow scope before any worktree or agent starts.
        let preflight =
            crate::command::commands::workflow_prerequisites::WorkflowPreflightPlan::for_workflow(
                &workflow,
                &self.session,
                &self.flags,
            )?;
        let (frozen_work_item, reviewed) =
            frontend.with(|f| self.review_work_item(Some(&preflight), discovery, f))?;
        let work_item = frozen_work_item.as_ref().map(|f| f.item.clone());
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

        // Track whether the vendor deprecation warning has already been emitted
        // so we never fire it twice (early CLI check + post-load TOML scan).
        let mut deprecation_warned = false;
        if let Some(agent) = self.flags.agent.as_deref() {
            deprecation_warned =
                frontend.with(|frontend| emit_deprecation_warning(agent, frontend));
        }

        // Emit deprecation warnings for legacy config fields.
        frontend.with(|frontend| LaunchPolicy::for_session(&self.session).warn_config(frontend));

        if self.flags.yolo && self.flags.worktree {
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: "--yolo implies --worktree. Running in isolated worktree.".into(),
            });
        }

        // After load: scan the workflow's per-step and workflow-level agents,
        // plus the session default (used when neither step nor workflow set an
        // agent). Per-step resolution mirrors WorkflowEngine::resolve_agent so
        // the warning fires for the same agent the engine will actually launch.
        if !deprecation_warned {
            for agent in workflow_agents(&workflow, &self.session) {
                if frontend.with(|frontend| emit_deprecation_warning(&agent, frontend)) {
                    deprecation_warned = true;
                    break;
                }
            }
        }

        // Warn (don't error) when context(workflow) appears in a setup or
        // teardown step's overlays — workflow step progression state is not
        // available during those phases, so the dynamic prompt fields will
        // be empty.
        frontend.with(|frontend| warn_context_workflow_in_phase(&workflow, frontend));
        let _ = deprecation_warned;

        // 2. Resolve mount scope — confirm with the user when cwd differs from git root.
        let cwd = self.session.working_dir().to_path_buf();
        let git_root_for_scope = self.session.git_root().to_path_buf();
        // A named project's scope was decided per binding when it was
        // created; its mounts come from the launch plan, never a mount scope.
        let mount_path = match if named_project {
            Ok(cwd.clone())
        } else {
            frontend.with(|frontend| MountScope::resolve(&cwd, &git_root_for_scope, frontend))
        } {
            Ok(p) => p,
            Err(e) => {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("exec workflow: mount scope resolution failed: {e}"),
                });
                return Err(e);
            }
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
        let mut worktree_path: Option<PathBuf> = None;
        // Set once the worktree branch below has asked the resume question, so
        // `execute_prepared` does not ask it a second time (WI-0115 §2). A run
        // without a worktree creates nothing before `execute_prepared`, so it
        // is left to ask there.
        let mut state_resume_settled = false;
        let plan_access = project_plan_access(command_access, self.flags.plan);
        // Named projects isolate every writable Git binding (§12.2). The set
        // is planned before anything is created: a writable plain-directory
        // binding is refused here.
        let isolate_bindings =
            named_project && self.flags.worktree && !self.session.session_type().is_remote();
        if isolate_bindings {
            if let Err(e) = preflight_before_worktrees(
                &self.engines,
                &self.session,
                plan_access,
                &workflow_launch_agents(&workflow, &self.session, &self.flags, &launch_modes),
                &self.flags.overlay,
            ) {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("exec workflow: {e}"),
                });
                return Err(e);
            }
        }
        let mut project_worktrees = if isolate_bindings {
            let pin = self
                .session
                .project()
                .ok_or(CommandError::ProjectPlanMissing)?;
            match crate::command::commands::worktree_lifecycle::ProjectWorktreeSet::plan(
                Arc::clone(&self.engines.git_engine),
                pin,
                uuid::Uuid::new_v4(),
                &WorktreeLifecycle::name_for(work_item.as_ref(), &workflow_path)
                    .in_project(&pin.dir_name),
                plan_access,
            ) {
                Ok(set) => Some(set),
                Err(e) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: {e}"),
                    });
                    return Err(e);
                }
            }
        } else {
            None
        };
        let project_primary_lifecycle = project_worktrees
            .as_ref()
            .and_then(|set| set.primary_lifecycle());
        let mut primary_existed = false;
        let mut resumed_run = false;
        let worktree_lifecycle = if self.flags.worktree
            && !self.session.session_type().is_remote()
            && (!named_project || project_primary_lifecycle.is_some())
        {
            let git_root = self.session.git_root().to_path_buf();
            let worktree_name = WorktreeLifecycle::name_for(work_item.as_ref(), &workflow_path);
            let opened = match project_primary_lifecycle {
                Some(lifecycle) => Ok(lifecycle),
                None => WorktreeLifecycle::open(
                    Arc::clone(&self.engines.git_engine),
                    git_root,
                    &worktree_name,
                ),
            };
            let lifecycle = match opened {
                Ok(l) => l,
                Err(e) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: failed to create worktree: {e}"),
                    });
                    return Err(e);
                }
            };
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
            let resumed = if !offer_resume {
                false
            } else {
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
                    StateResumeOutcome::Proceed { resumed } => resumed,
                }
            };
            state_resume_settled = true;
            resumed_run = resumed;

            frontend
                .resolve_project_source_statuses(&mut project_worktrees)
                .await?;
            let lifecycle = project_worktrees
                .as_ref()
                .and_then(|set| set.primary_lifecycle())
                .unwrap_or(lifecycle);
            primary_existed = lifecycle.worktree_path().exists();
            let prepared_worktree = frontend
                .prepare_worktree(
                    lifecycle,
                    // An accepted resume is an answer to the existing-worktree
                    // question: the saved run lives in that worktree, and
                    // recreating it would throw away both the commits and the
                    // state we just rewound. An explicit
                    // `--on-existing-worktree` still wins.
                    existing_worktree_choice(self.flags.on_existing_worktree, resumed),
                )
                .await;
            let (lifecycle, wt_path) = match prepared_worktree {
                Ok(prepared) => prepared,
                Err(e) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: worktree prepare failed: {e}"),
                    });
                    return Err(e);
                }
            };
            worktree_path = Some(wt_path);
            Some(lifecycle)
        } else {
            None
        };

        // Prepare every secondary binding now that the primary exists. Until
        // a container starts, `prelaunch` owns what this attempt created: any
        // failure, cancellation or early return from here removes only the
        // clean, unused worktrees it added and names the rest.
        let mut checkouts = Vec::new();
        let mut prelaunch = None;
        if let (Some(set), Some(path), Some(lifecycle)) = (
            project_worktrees.as_mut(),
            worktree_path.as_ref(),
            worktree_lifecycle.as_ref(),
        ) {
            let primary = PrimaryWorktree {
                path: path.clone(),
                reused: primary_existed,
                branch: Some(lifecycle.branch().to_string()),
                created: lifecycle.created_worktree().cloned(),
                resumed: resumed_run,
            };
            match frontend.with(|frontend| set.after_primary_guarded(primary, frontend)) {
                Ok((prepared, mut guard)) => {
                    guard.report_to(frontend.prelaunch_reporter());
                    checkouts = prepared;
                    prelaunch = Some(guard);
                }
                Err(e) => {
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: project worktree prepare failed: {e}"),
                    });
                    return Err(e);
                }
            }
        }
        // One immutable plan for every container of this invocation.
        // The run holds the project's use (and, with a writable setup mount,
        // writable-setup) lease until it ends, so the project cannot be
        // deleted or its settings edited under a live container (M3/F06).
        let (project_plan, project_leases) = match resolve_workflow_plan(
            &self.engines,
            &self.session,
            plan_access,
            &checkouts,
            &workflow_launch_agents(&workflow, &self.session, &self.flags, &launch_modes),
        )
        .and_then(|plan| {
            let leases = crate::command::commands::chat::project_launch::leases(
                &self.session,
                plan.as_deref(),
                self.engines.runtime.as_ref(),
            )?;
            let contexts = match &plan {
                Some(_) => ProjectRun::context_identities(&self.session, &self.engines)?,
                None => Default::default(),
            };
            Ok((plan, (leases, contexts)))
        }) {
            Ok(admitted) => admitted,
            Err(e) => {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("exec workflow: {e}"),
                });
                return Err(e);
            }
        };

        // 4b. Override mount path when a worktree is active so setup/teardown
        // containers bind to the worktree checkout, not the main repo.
        let mount_path = if let Some(ref wt) = worktree_path {
            wt.clone()
        } else {
            mount_path
        };

        // 4c. When running in a worktree, compute an extra overlay that mounts
        // the main repo's `.git` directory into setup/teardown containers.
        // Without this, the worktree's `.git` pointer file references a host
        // path that doesn't exist inside the container, breaking all git ops.
        let worktree_git_mount: Option<crate::engine::container::options::OverlaySpec> =
            if worktree_path.is_some() && project_plan.is_none() {
                worktree_git_overlay(&self.engines.git_engine, &git_root_for_scope, &mount_path)?
            } else {
                None
            };

        // 5. Parse CLI overlay specs early so errors surface before PTY is activated.
        let cli_typed = {
            let mut all = Vec::new();
            for s in &self.flags.overlay {
                match parse_overlay_list_with_env(s, self.session.env()) {
                    Ok(parsed) => all.extend(parsed),
                    Err(reason) => {
                        let e = CommandError::InvalidOverlaySpec {
                            spec: s.clone(),
                            reason,
                        };
                        frontend.write_message(UserMessage {
                            level: MessageLevel::Error,
                            text: format!("exec workflow: invalid overlay spec: {e}"),
                        });
                        return Err(e);
                    }
                }
            }
            all
        };

        let prepared = PreparedRun {
            invocation_id: None,
            workflow,
            workflow_path,
            work_item_context,
            work_item_overlay,
            cli_typed,
            mount_path,
            worktree_path,
            worktree_lifecycle,
            worktree_git_mount,
            git_root_for_scope,
            cwd,
            original_session: self.session,
            launch_modes,
            skip_state_resume_prompt: state_resume_settled,
            agent_authored: false,
            prerequisites,
            project: project_plan
                .map(|plan| -> Result<_, CommandError> {
                    Ok(ProjectRun {
                        git_sources: super::publication::capture_sources(
                            &plan,
                            &self.engines.git_engine,
                        )?,
                        plan,
                        worktrees: project_worktrees,
                        _leases: project_leases.0,
                        contexts: project_leases.1,
                        prelaunch,
                    })
                })
                .transpose()?,
        };
        execute_prepared_with_outputs(
            &self.flags,
            &self.engines,
            prepared,
            frontend,
            self.squad_identity.as_ref(),
            self.task_workspace.as_deref(),
            self.image_root.as_deref(),
            self.workflow_state_root.as_deref(),
            self.managed_session.as_ref(),
            &self.cancel,
            self.output_dir.as_deref(),
            self.workspace_access,
            self.settings_profile.as_ref(),
            self.profile_owner,
            self.publication_owner,
        )
        .await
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

/// Each agent step's route for the `--plan` preflight (WI 0070), resolved
/// the way the step will launch: agent step > workflow > config, model step
/// > workflow > config, launch mode from the ACP preflight.
fn native_mode_steps(
    workflow: &crate::data::workflow_definition::Workflow,
    session: &Session,
    flags: &ExecWorkflowCommandFlags,
    launch_modes: &std::collections::HashMap<String, crate::data::config::agents::LaunchMode>,
) -> Result<Vec<crate::command::commands::workspace_access::NativeModeStep>, CommandError> {
    if !flags.plan {
        return Ok(Vec::new());
    }
    let config = workflow_effective_config(session, flags)?;
    let default_agent = config.agent();
    let default_model = config.model();
    workflow
        .steps
        .iter()
        .map(|step| {
            let name = step
                .agent
                .as_deref()
                .or(workflow.agent.as_deref())
                .or(default_agent.as_deref())
                .ok_or_else(|| {
                    CommandError::Other(format!(
                        "workflow step '{}' resolves to no agent",
                        step.name
                    ))
                })?;
            Ok(crate::command::commands::workspace_access::NativeModeStep {
                step: step.name.clone(),
                agent: crate::data::session::AgentName::new(name)?,
                launch_mode: launch_modes.get(&step.name).copied().unwrap_or_default(),
                non_interactive: flags.non_interactive,
                model_requested: step.model.is_some()
                    || workflow.model.is_some()
                    || default_model.is_some(),
            })
        })
        .collect()
}
