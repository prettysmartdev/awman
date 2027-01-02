//! Workflow prerequisites for `exec workflow` (WI 0149): the start-of-run
//! flow, `--check-prerequisites`, and turning the run's grants into each
//! setup/teardown container's overlays, env and step command options.
//!
//! A child module of `exec_workflow`. The grants built here are held by the
//! command (in `PreparedRun`) for the life of the run and are never put on a
//! `Session`; only the secret-free report is mirrored there.

use super::*;
use crate::command::commands::agent_trust::AgentTrustFrontend;
use crate::command::commands::aw_manifest_trust::Boxed;
pub(crate) use crate::command::commands::workflow_prerequisites::PreparedPrerequisites;
use crate::command::commands::workflow_prerequisites::{
    PrerequisiteReportNext, WorkflowPreflightPlan, WorkflowPrerequisiteFlow,
    WorkflowPrerequisiteFlowOptions,
};
use crate::data::session::AgentName;
use crate::data::workflow_definition::{SetupStep, TeardownStep};
use crate::data::workflow_prerequisites::{
    PrerequisiteOrigin, PrerequisiteStepKind, WorkflowPrerequisiteReport,
};
use crate::engine::agent::aw::AdmittedAwManifest;
use crate::engine::overlay::prerequisite_grants::{GrantOverlays, GrantTarget};
use crate::engine::workflow::step_commands::StepCommandOptions;

pub(crate) use crate::command::commands::checkout_naming::NamingDraft;

/// What the start-of-run review (stage C) decided.
pub(crate) enum PrerequisiteReview {
    /// Accepted: the names (if any) are final in the caller's draft and
    /// remediation may start.
    Accepted(Box<AcceptedReview>),
    /// `--check-prerequisites`: nothing else runs.
    CheckOnly(ExecWorkflowOutcome),
}

/// The accepted review, carried into remediation (stage D).
pub(crate) struct AcceptedReview {
    flow: WorkflowPrerequisiteFlow,
    report: WorkflowPrerequisiteReport,
    pub(super) can_ask: bool,
}

pub(crate) use crate::command::work_item::FrozenWorkItem;

pub(super) struct ReviewedPrerequisites {
    needs: crate::data::workflow_prerequisites::WorkflowPrerequisites,
    report: WorkflowPrerequisiteReport,
}

use crate::command::commands::agent_trust::{check_agent_trust, TrustCheck};

impl ExecWorkflowCommand {
    /// A check-only run must never ask to persist a definition approval.
    pub(super) fn workflow_trust_checks(
        &self,
        plan: &WorkflowPreflightPlan,
    ) -> Result<Vec<TrustCheck>, CommandError> {
        let mut pending = vec![];
        for agent in plan.image_agents()? {
            let check = check_agent_trust(&self.session, &agent)?;
            if let TrustCheck::Pending(ref approval) = check {
                if self.flags.prerequisites.check_only {
                    return Err(approval.untrusted_error());
                }
                pending.push(check);
            }
        }
        Ok(pending)
    }

    pub(super) fn approve_workflow_agents(
        &self,
        checks: Vec<TrustCheck>,
        frontend: &SharedWorkflowFrontend,
    ) -> Result<(), CommandError> {
        for check in checks {
            frontend.with(|f| check.ask(f))?;
        }
        Ok(())
    }

    /// Read-only work-item stage of the existing prerequisite review. Complete
    /// this before template expansion, worktree planning or image preparation.
    /// An ambiguous item's choice is summarized by `plan`, the run's
    /// complete scope.
    pub(super) fn review_work_item(
        &self,
        plan: &WorkflowPreflightPlan,
        discovery: crate::command::work_item::WorkItemDiscovery,
        frontend: &mut dyn ExecWorkflowCommandFrontend,
    ) -> Result<(Option<FrozenWorkItem>, Option<ReviewedPrerequisites>), CommandError> {
        use crate::data::workflow_prerequisites::{
            PrerequisiteCheck, PrerequisiteStatus, WorkflowPrerequisite,
        };
        let mut reviewed = None;
        if let crate::command::work_item::WorkItemDiscovery::Ambiguous {
            candidates,
            unavailable,
            ..
        } = &discovery
        {
            let flow = self.prerequisite_flow(plan.needs.origin);
            let can_ask = !self.flags.prerequisites.check_only
                && !self.flags.non_interactive
                && frontend.can_ask_prerequisites();
            let mut report = flow.preflight_with_messages(&plan.needs, can_ask, frontend);
            report.checks.insert(0, PrerequisiteCheck {
                prerequisite: WorkflowPrerequisite::WorkItemSelection,
                status: PrerequisiteStatus::Missing,
                explanation: format!("Choose a work item from {} verified candidates; {} sources could not be verified.", candidates.len(), unavailable.len()),
                needed_by: vec![],
                remediations: vec![],
            });
            // No names exist before the item is chosen; `n` is offered by
            // the review that follows the choice.
            let decision = frontend.show_workflow_prerequisites(
                &report,
                if can_ask {
                    PrerequisiteReportNext::Questions {
                        unresolved: flow
                            .options()
                            .policy
                            .unresolved_or(crate::data::config::workflows::UnresolvedMode::Warn),
                    }
                } else {
                    PrerequisiteReportNext::CheckOnly
                },
            )?;
            if decision == crate::data::naming_review::PrerequisiteReviewDecision::Cancel {
                return Err(CommandError::Aborted);
            }
            reviewed = Some(ReviewedPrerequisites {
                needs: plan.needs.clone(),
                report,
            });
        }
        let frozen = self.freeze_work_item(discovery, frontend)?;
        if let Some(reviewed) = &mut reviewed {
            let check = &mut reviewed.report.checks[0];
            check.status = PrerequisiteStatus::Satisfied;
            check.explanation = frozen
                .as_ref()
                .map(|f| f.origin_note.clone())
                .unwrap_or_default();
        }
        Ok((frozen, reviewed))
    }

    /// Choose and freeze the discovered work item, without a prerequisite
    /// summary: for a dynamic run that may resume, whose scope is not known
    /// until the resume question is answered. An ambiguous item goes
    /// through [`Self::review_work_item`] instead.
    pub(super) fn freeze_work_item(
        &self,
        discovery: crate::command::work_item::WorkItemDiscovery,
        frontend: &mut dyn ExecWorkflowCommandFrontend,
    ) -> Result<Option<FrozenWorkItem>, CommandError> {
        let resolver = crate::command::work_item::WorkItemResolver::new(
            self.session.clone(),
            Arc::clone(&self.engines.git_engine),
        );
        crate::command::work_item::review_discovered_work_item(
            discovery,
            &resolver.project_name(),
            self.flags.prerequisites.check_only || self.unattended(frontend),
            self.session.project().is_some(),
            frontend,
        )
    }

    /// The flow for this command, rooted at the session's git root.
    pub(super) fn prerequisite_flow(&self, origin: PrerequisiteOrigin) -> WorkflowPrerequisiteFlow {
        let phase_image = resolve_phase_image(
            &self.session,
            self.image_root
                .as_deref()
                .unwrap_or(self.session.git_root()),
            self.engines.runtime.capabilities().image_acquisition,
        );
        let mut options = WorkflowPrerequisiteFlowOptions::for_session(
            &self.session,
            self.frontend_kind,
            &self.flags.prerequisites,
            self.flags.stored_prerequisite_policy.as_deref(),
            self.prerequisite_origin.unwrap_or(origin),
            Some(phase_image),
        );
        options.worktree_planned = self.flags.worktree || self.flags.dynamic;
        options.scope = self.prerequisite_scope;
        if let Some(answers) = &self.preset_answers {
            options.headless = answers.clone();
        }
        WorkflowPrerequisiteFlow::new(&self.engines, &self.session, options)
    }

    /// Stage C of the start-of-run order (WI 0172): probe read-only, then
    /// show the initial review with every repository's branch/worktree
    /// names and loop on its typed decision (Enter continues, `n` edits the
    /// names, Cancel aborts) until the whole draft validates. Nothing here
    /// writes configuration, credentials, images, repositories, leases,
    /// allocation records or workflow state. `--check-prerequisites` stops
    /// here.
    ///
    /// `naming` is the run's draft when an interactive run will create
    /// checkouts; the review is then shown even when no check needs
    /// attention and when a work-item review already showed the report.
    pub(super) async fn review_prerequisites(
        &self,
        plan: &WorkflowPreflightPlan,
        work_item: Option<&FrozenWorkItem>,
        reviewed: Option<ReviewedPrerequisites>,
        naming: Option<&mut NamingDraft>,
        workflow_name: String,
        frontend: &SharedWorkflowFrontend,
    ) -> Result<PrerequisiteReview, CommandError> {
        let flow = self.prerequisite_flow(plan.needs.origin);
        let can_ask =
            !self.flags.prerequisites.check_only && frontend.with(|f| f.can_ask_prerequisites());
        let reviewed = reviewed.filter(|review| review.needs == plan.needs);
        let already_shown = reviewed.is_some();
        let mut report = match reviewed {
            Some(review) => review.report,
            None => frontend.with(|f| flow.preflight_with_messages(&plan.needs, can_ask, f)),
        };
        if self.session.project().is_some() {
            if let Some(item) = work_item {
                report.notes.push(item.origin_note.clone());
            }
        }
        if self.flags.prerequisites.check_only {
            report.naming = naming.map(|draft| draft.plan.review().read_only());
            frontend.with(|f| {
                f.show_workflow_prerequisites(&report, PrerequisiteReportNext::CheckOnly)
            })?;
            self.record_prerequisite_report(&report).await;
            return Ok(PrerequisiteReview::CheckOnly(ExecWorkflowOutcome {
                leader_verdict: None,
                prerequisites: Some(report.clone()),
                workflow: workflow_name,
                exit_code: Some(WorkflowPrerequisiteFlow::check_only_exit_code(&report)),
                worktree_used: false,
            }));
        }
        let naming = naming.filter(|_| can_ask);
        if can_ask && (!already_shown || naming.is_some()) {
            let next = PrerequisiteReportNext::Questions {
                unresolved: flow
                    .options()
                    .policy
                    .unresolved_or(crate::data::config::workflows::UnresolvedMode::Warn),
            };
            frontend.with(|f| self.review_loop(&mut report, next, naming, f))?;
        }
        Ok(PrerequisiteReview::Accepted(Box::new(AcceptedReview {
            flow,
            report,
            can_ask,
        })))
    }

    /// Show `report` and act on its decision until Continue is accepted.
    /// With a naming draft, Continue validates the whole draft first and a
    /// refused draft shows the review again with each problem on its field.
    pub(super) fn review_loop(
        &self,
        report: &mut WorkflowPrerequisiteReport,
        next: PrerequisiteReportNext,
        mut naming: Option<&mut NamingDraft>,
        f: &mut dyn ExecWorkflowCommandFrontend,
    ) -> Result<(), CommandError> {
        use crate::data::naming_review::PrerequisiteReviewDecision as Decision;
        let git = Arc::clone(&self.engines.git_engine);
        loop {
            if let Some(draft) = naming.as_deref() {
                report.naming = Some(draft.plan.review());
            }
            match f.show_workflow_prerequisites(report, next)? {
                Decision::Cancel => return Err(CommandError::Aborted),
                Decision::EditNames => {
                    if let Some(draft) = naming.as_deref_mut().filter(|d| d.plan.review().editable)
                    {
                        let NamingDraft { plan, cursor } = draft;
                        crate::command::commands::checkout_naming::run_naming_editor(
                            plan,
                            &git,
                            cursor,
                            &mut |request| f.edit_checkout_names(request),
                        )?;
                    }
                }
                Decision::Continue => match naming.as_deref_mut() {
                    None => return Ok(()),
                    Some(draft) => {
                        if crate::command::commands::checkout_naming::accept_draft_or_explain(
                            &mut draft.plan,
                            &git,
                            f,
                        )? {
                            report.naming = Some(draft.plan.review());
                            return Ok(());
                        }
                    }
                },
            }
        }
    }

    /// Stage D: the existing remediation after the review was accepted —
    /// questions, grants and image preparation. `images_prepared`: the caller
    /// already made every image ready (a squad run), so they are only
    /// reported, never refreshed or built again.
    pub(super) async fn remediate_prerequisites(
        &self,
        plan: &WorkflowPreflightPlan,
        accepted: AcceptedReview,
        images_prepared: bool,
        frontend: &SharedWorkflowFrontend,
    ) -> Result<Box<PreparedPrerequisites>, CommandError> {
        let AcceptedReview {
            flow,
            report,
            can_ask,
        } = accepted;
        let mut report = report;
        // Only rerun checks that can require a probe container. Keep the
        // original report's work-item selection, notes and accepted draft.
        use crate::data::workflow_prerequisites::WorkflowPrerequisite as Need;
        if can_ask && flow.options().worktree_planned {
            let mut deferred = plan.needs.clone();
            deferred.needs.retain(|n| {
                matches!(
                    n.prerequisite,
                    Need::ContainerTool { .. } | Need::PushAuth { .. } | Need::PushAuthSsh { .. }
                )
            });
            if !deferred.needs.is_empty() {
                let checked = flow.preflight(&deferred, can_ask);
                for current in &mut report.checks {
                    if let Some(check) = checked
                        .checks
                        .iter()
                        .find(|c| c.prerequisite == current.prerequisite)
                    {
                        *current = check.clone();
                    }
                }
            }
        }
        let prepared = frontend.with(|f| flow.prepare_report(report, f, false));
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                if let CommandError::WorkflowPrerequisitesUnresolved { report } = &e {
                    self.record_prerequisite_report(report).await;
                }
                frontend.with(|f| {
                    f.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text: format!("exec workflow: {e}"),
                    })
                });
                return Err(e);
            }
        };
        if self.session.project().is_some() {
            let identity_note = if prepared.grants.identity.is_some() {
                "Project commits use this run's granted fixed Git identity in every repository."
            } else {
                "Project commits use each selected repository's own Git identity; a missing identity fails that commit with Git's message."
            };
            prepared.report.notes.push(identity_note.into());
            frontend.with(|f| {
                f.write_message(UserMessage {
                    level: MessageLevel::Info,
                    text: identity_note.into(),
                })
            });
        }
        // An aw approval is about the checkout the agent will actually
        // see. Defer image work until that checkout exists.
        if !plan.image_agents()?.iter().any(|a| a.as_str() == "aw") {
            self.finish_images(plan, &mut prepared, can_ask, images_prepared, frontend)
                .await?;
        }
        Ok(Box::new(prepared))
    }

    fn finish_images<'a>(
        &'a self,
        plan: &'a WorkflowPreflightPlan,
        prepared: &'a mut PreparedPrerequisites,
        can_ask: bool,
        images_prepared: bool,
        frontend: &'a SharedWorkflowFrontend,
    ) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
        Box::pin(async move {
            let image_result = plan
                .prepare_images(
                    &mut prepared.report,
                    &self.engines,
                    &self.session,
                    (!can_ask).then_some(prepared.flow.options().headless.clone()),
                    images_prepared,
                    &self.cancel,
                    &mut frontend.clone(),
                )
                .await;
            // A cancelled run ends here: nothing was decided to report.
            if let Err(CommandError::Aborted) = image_result {
                return Err(CommandError::Aborted);
            }
            if !can_ask {
                frontend.with(|f| {
                    f.show_workflow_prerequisites(&prepared.report, PrerequisiteReportNext::Decided)
                })?;
            }
            self.record_prerequisite_report(&prepared.report).await;
            image_result
        })
    }

    /// The image work [`Self::remediate_prerequisites`] deferred until the
    /// run's checkout existed, after the aw inputs there are approved.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_deferred_images<'a>(
        &'a self,
        plan: &'a WorkflowPreflightPlan,
        prepared: &'a mut PreparedPrerequisites,
        can_ask: bool,
        images_prepared: bool,
        run: &'a super::execute::RunWorktrees,
        workflow: Option<&'a Workflow>,
        mount: &'a Path,
        frontend: &'a SharedWorkflowFrontend,
    ) -> Boxed<impl std::future::Future<Output = Result<(), CommandError>> + 'a> {
        Box::pin(async move {
            let unattended = frontend.with(|f| self.unattended(f));
            let Some(reviewed) = self
                .check_aw_before_images(
                    &plan.image_agents()?,
                    run.path.as_deref(),
                    run.project.as_ref().map(|p| &p.plan),
                    workflow,
                    mount,
                    &mut frontend.clone(),
                    !unattended,
                )
                .await?
            else {
                return Ok(());
            };
            self.finish_images(plan, prepared, can_ask, images_prepared, frontend)
                .await?;
            crate::command::launch::off_executor(move || {
                for admitted in reviewed {
                    admitted.revalidate()?;
                }
                Ok(())
            })
            .await
        })
    }

    /// Inspect and review the aw inputs of every launch of a run, before its
    /// images are prepared: `workflow`'s steps, or the leader when it does not
    /// exist yet. `None` when none of `agents` is aw. A squad run calls it
    /// for the pool whose images it prepares itself.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_aw_before_images<'a, F: AgentTrustFrontend + UserMessageSink>(
        &'a self,
        agents: &'a [AgentName],
        worktree: Option<&'a Path>,
        project: Option<&'a Arc<crate::data::project::ResolvedProjectWorkspace>>,
        workflow: Option<&'a Workflow>,
        mount: &'a Path,
        frontend: &'a mut F,
        can_ask: bool,
    ) -> Boxed<
        impl std::future::Future<Output = Result<Option<Vec<Arc<AdmittedAwManifest>>>, CommandError>>
            + 'a,
    > {
        Box::pin(async move {
            use crate::data::workflow_definition::AgentSource;
            let Some(agent) = agents.iter().find(|a| a.as_str() == "aw") else {
                return Ok(None);
            };
            let session = if let Some(p) = worktree {
                Session::open_worktree_with_invoker_config(p.into(), p.into(), &self.session)?
            } else if project.is_none()
                && mount != self.session.git_root()
                && !self
                    .session
                    .workspace_exclusion_declarations()
                    .map_err(crate::data::error::DataError::from)?
                    .is_empty()
            {
                self.session.scoped_to_directory(mount)?
            } else {
                self.session.clone()
            };
            let admission = self.run_admission()?;
            let config = super::factory::workflow_agent_flags(
                &self.session,
                workflow
                    .and_then(|w| w.agent.clone())
                    .or_else(|| self.flags.agent.clone()),
                self.flags.agent_flags.clone(),
            );
            let steps = match workflow {
                Some(w) => admission
                    .launched(w)?
                    .into_iter()
                    .filter(|a| a.agent == "aw")
                    .map(|a| match a.source {
                        AgentSource::Step(s) => Some(s),
                        AgentSource::Remediation(_) => None,
                    })
                    .collect::<Vec<_>>(),
                None => vec![None],
            };
            let mut reviewed = Vec::new();
            let mut warned = std::collections::BTreeSet::new();
            for step in steps {
                let access = step.map_or_else(
                    || admission.access().agent(),
                    |s| admission.access().step(s),
                );
                let (workspace_plan, working_dir_override) = super::factory::step_project_view(
                    project,
                    step.and_then(|s| s.repo.as_deref()),
                    step.and_then(|s| s.repos.as_deref()),
                    access,
                )?;
                let mut options = AgentRunOptions {
                    workspace_plan,
                    working_dir_override,
                    command_secrets: self.engines.command_secrets(),
                    agent_flags: Some(config.agent_flags("aw")),
                    agent_flags_origin: Some(super::factory::flag_origin(&config)),
                    non_interactive: !can_ask,
                    ..Default::default()
                };
                let collected = self.session.collected_overlays_from(
                    admission.overlays().to_vec(),
                    self.flags.overlay_source,
                    workflow.and_then(|w| w.overlays.as_deref()),
                    step.and_then(|s| s.overlays.as_deref()),
                )?;
                crate::command::commands::launch_policy::apply_collected_overlays(
                    collected,
                    &mut options,
                );
                let engine = crate::command::commands::workspace_access::agent_engine_for(
                    access,
                    &self.engines.agent_engine,
                );
                let engine = std::sync::Arc::new(
                    (*engine)
                        .clone()
                        .with_workspace_exclusion_session(self.session.clone()),
                );
                crate::command::commands::aw_manifest_trust::check_once(
                    &engine,
                    &session,
                    agent,
                    &mut options,
                    frontend,
                    &mut warned,
                )
                .await?;
                reviewed.extend(options.aw_manifest);
            }
            Ok(Some(reviewed))
        })
    }

    /// An interactively accepted name was claimed between the review and
    /// exclusive creation (stage E). Show the same review again with the
    /// draft, the field error and an available alternative; remediation
    /// already done is kept and not repeated.
    pub(super) fn review_names_after_conflict(
        &self,
        report: &mut WorkflowPrerequisiteReport,
        draft: &mut NamingDraft,
        frontend: &SharedWorkflowFrontend,
    ) -> Result<(), CommandError> {
        let next = PrerequisiteReportNext::RetryCheckout;
        frontend.with(|f| self.review_loop(report, next, Some(draft), f))
    }

    /// Mirror the (secret-free) report into the shared session for viewers.
    pub(super) async fn record_prerequisite_report(&self, report: &WorkflowPrerequisiteReport) {
        if let Some(session) = &self.managed_session {
            session
                .write()
                .await
                .state_mut()
                .record_workflow_prerequisites(report.clone());
        }
    }
}

/// Stable message prefix (WI 0145) of a `push_branch`/`pull_branch` step of a
/// `git_auth` session targeting another repository.
pub(crate) const SESSION_GIT_AUTH_SCOPE_MISMATCH: &str = "session_git_auth_scope_mismatch";

/// Per-step command options, keyed by phase and step index.
pub(crate) type StepCommandOptionsByStep = Vec<((PhaseKind, usize), StepCommandOptions)>;

/// The grant overlays for one phase, one entry per step, appended after the
/// user's and the step's own overlays. Also returns the per-step command
/// options (SSH key / HTTPS token push auth) the engine renders steps with.
///
/// Only `OverlayEngine::prerequisite_grant_overlays` turns grants into mounts
/// or env; step kinds that never receive credentials (`run_shell`,
/// `run_script`, `checkout_create_branch`, `poll_ci`) get only the run-wide
/// fixed identity from it. Secret values go
/// into the launch env map, which reaches the container by name only.
pub(crate) fn apply_grant_overlays(
    engines: &Engines,
    prepared: &PreparedPrerequisites,
    phase: PhaseKind,
    kinds: &[(PrerequisiteStepKind, Option<String>)],
    resolved: &mut [PhaseOverlayResult],
    image_tag: &str,
    sink: &mut dyn UserMessageSink,
) -> (Vec<(usize, GrantOverlays)>, StepCommandOptionsByStep) {
    // `resolve_phase_overlays` already looked up this image's home for every
    // entry; an entry it refused is an `Err` in `resolved` and gets no grant.
    let container_home = engines
        .container_runtime
        .as_ref()
        .and_then(|rt| rt.image_home_dir(image_tag).ok().flatten());
    let mut keep = Vec::new();
    let mut options = Vec::new();
    // Match the session scope before granting a private in-container helper.
    let session_socket = engines.ephemeral_secrets.container_git_socket();
    for (index, (kind, remote)) in kinds.iter().enumerate() {
        let Some(Ok((overlays, env))) = resolved.get_mut(index) else {
            continue;
        };
        let remote_url = remote
            .as_deref()
            .or(Some("origin"))
            .and_then(|r| prepared.remote(r));
        let target = GrantTarget {
            git_source: prepared.flow.workflow_git_source(),
            repo: Some(
                prepared
                    .flow
                    .options()
                    .worktree
                    .as_deref()
                    .unwrap_or(&prepared.flow.options().git_root),
            ),
            step_kind: *kind,
            phase,
            container_home: container_home.as_deref(),
            remote: remote_url.as_ref(),
            session_git_socket: session_socket
                .as_ref()
                .filter(|listener| {
                    remote_url
                        .as_ref()
                        .is_some_and(|r| listener.matches_url(&r.redacted))
                })
                .map(|listener| listener.as_ref()),
        };
        let grant = match engines
            .overlay_engine
            .prerequisite_grant_overlays(&target, &prepared.grants)
        {
            Ok(grant) => grant,
            Err(e) => {
                sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!(
                        "{} step {index} ({}): workflow prerequisite grants not applied: {e}",
                        phase.label(),
                        kind.label()
                    ),
                });
                resolved[index] = Err(CommandError::Other(format!(
                    "workflow prerequisite grants unavailable: {e}"
                )));
                continue;
            }
        };
        if session_socket.is_some()
            && session_socket.as_ref().is_some_and(|listener| {
                !remote_url
                    .as_ref()
                    .is_some_and(|r| listener.matches_url(&r.redacted))
            })
            && matches!(
                kind,
                PrerequisiteStepKind::PushBranch | PrerequisiteStepKind::PullBranch
            )
            && grant.push_auth == crate::engine::workflow::step_commands::PushAuth::None
            && remote_url.as_ref().is_some_and(|r| {
                let lower = r.redacted.to_ascii_lowercase();
                lower.starts_with("https://") || lower.starts_with("http://")
            })
        {
            if let Some(slot) = resolved.get_mut(index) {
                *slot = Err(CommandError::Other(format!(
                    "{SESSION_GIT_AUTH_SCOPE_MISMATCH}: {} step {index} ({}) targets a repository outside the session credential's scope",
                    phase.label(),
                    kind.label()
                )));
            }
            continue;
        }
        // The run's fixed identity reaches every setup/teardown container,
        // including steps that receive no credential.
        env.add_grant(&grant);
        if grant.is_empty() {
            continue;
        }
        overlays.extend(grant.overlays.iter().cloned());
        if !grant.display.is_empty() {
            sink.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!(
                    "{} step {index} ({}): {}",
                    phase.label(),
                    kind.label(),
                    grant.display.join(", ")
                ),
            });
        }
        options.push((
            (phase, index),
            StepCommandOptions {
                push_auth: grant.push_auth.clone(),
                remote_url: remote_url.as_ref().map(|r| {
                    prepared
                        .grants
                        .ssh_transports
                        .get(&r.redacted)
                        .map_or_else(|| r.redacted.clone(), |u| u.expose().to_string())
                }),
            },
        ));
        keep.push((index, grant));
    }
    (keep, options)
}

/// Step kind and remote (name or URL) of every teardown step.
pub(crate) fn teardown_grant_kinds(
    steps: &[TeardownStep],
) -> Vec<(PrerequisiteStepKind, Option<String>)> {
    steps
        .iter()
        .map(|step| {
            let remote = match step {
                TeardownStep::PushBranch { remote, .. } => remote.clone(),
                _ => None,
            };
            (PrerequisiteStepKind::of_teardown(step), remote)
        })
        .collect()
}

/// Step kind and remote (name or URL) of every setup step.
pub(crate) fn setup_grant_kinds(
    steps: &[SetupStep],
) -> Vec<(PrerequisiteStepKind, Option<String>)> {
    steps
        .iter()
        .map(|step| {
            let remote = match step {
                SetupStep::PullBranch { remote, .. } => remote.clone(),
                SetupStep::CloneRepo { url, .. } => Some(url.clone()),
                _ => None,
            };
            (PrerequisiteStepKind::of_setup(step), remote)
        })
        .collect()
}
