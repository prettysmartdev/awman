//! Setup and teardown phases, their remediation (`on_failure`) path, and the
//! failure artefacts a remediation agent is handed.
//!
//! Split out of `workflow/mod.rs` by WI 0114 F-51. A child module of
//! `workflow`, so it reaches `WorkflowEngine`'s private fields exactly as the
//! code did before the move; methods it defines are `pub(super)` so the
//! other halves of the engine can still call them.

use super::factory::succeeded;
use super::*;

impl WorkflowEngine {
    /// Declare setup and teardown before either runs, with substituted
    /// descriptions. A resumed phase with the same number of steps keeps its
    /// recorded statuses, including a setup phase that will be skipped.
    /// Persists once so clients immediately see the whole workflow.
    pub fn declare_phase_steps(
        &mut self,
        setup: &[crate::data::workflow_definition::SetupStep],
        teardown: &[crate::data::workflow_definition::TeardownStep],
    ) -> Result<(), EngineError> {
        {
            let steps: Vec<_> = setup
                .iter()
                .map(|s| s.substitute(self.work_item_context.as_ref()))
                .collect();
            self.refresh_phase_states(PhaseKind::Setup, &steps);
        }
        {
            let steps: Vec<_> = teardown
                .iter()
                .map(|s| s.substitute(self.work_item_context.as_ref()))
                .collect();
            self.refresh_phase_states(PhaseKind::Teardown, &steps);
        }
        if !self.state.setup_completed
            && !setup.is_empty()
            && self.state.current_phase == crate::data::workflow_state::WorkflowPhase::Main
            && self
                .state
                .step_states
                .values()
                .all(|s| matches!(s, StepState::Pending))
        {
            self.state.current_phase = crate::data::workflow_state::WorkflowPhase::Setup;
        }
        self.persist()
    }

    /// Refresh descriptions without losing completed phase statuses on resume.
    fn refresh_phase_states<S: PhaseStepSpec>(&mut self, kind: PhaseKind, steps: &[S]) {
        use crate::data::workflow_state::{PhaseStepState, PhaseStepStatus};
        let states = self.state.phase_step_states_mut(kind);
        if states.len() == steps.len() {
            for (state, step) in states.iter_mut().zip(steps) {
                state.description = step.description();
            }
        } else {
            *states = steps
                .iter()
                .map(|s| PhaseStepState {
                    description: s.description(),
                    status: PhaseStepStatus::Pending,
                })
                .collect();
        }
    }

    /// Refresh declared descriptions and reset statuses on phase entry, since
    /// resume re-runs every step. Rebuild only when the step count changed.
    /// `steps` already have work-item substitution applied.
    fn reset_or_rebuild_phase_states<S: PhaseStepSpec>(&mut self, kind: PhaseKind, steps: &[S]) {
        self.refresh_phase_states(kind, steps);
        for state in self.state.phase_step_states_mut(kind) {
            state.status = crate::data::workflow_state::PhaseStepStatus::Pending;
        }
    }

    /// Run one shell phase, asking the caller for a fresh container per step.
    ///
    /// `container_for_step(step)` is invoked once per step (and again for
    /// each `on_failure` retry) and must return a
    /// container with that step's overlays/env applied — and only that step's.
    /// The returned container is dropped when the step finishes, which kills
    /// the container via `BackgroundContainer::drop`. This is what gives each
    /// step its own isolated resource set (WI-0082): two teardown entries
    /// declaring `overlays = ["ssh()"]` and `overlays = ["env(GITHUB_TOKEN)"]`
    /// must NOT each see both.
    ///
    /// A failing step does not stop the phase unless its `abort_on_failure`
    /// flag is set; failures are recorded and the phase continues
    /// (best-effort). When the per-step container factory itself fails (an
    /// overlay won't resolve, the runtime can't start the container) the step
    /// is recorded as `Failed` the same way a non-zero exit code is.
    ///
    /// Callers decide *whether* teardown runs at all — see
    /// [`WorkflowEngine::teardown_applies`].
    ///
    /// Before F-34 this was two functions, `run_setup` and `run_teardown`,
    /// with a further four twinned helpers beneath them. Teardown's richer
    /// behaviour is now the common behaviour, so a failing **setup** step with
    /// an `on_failure` agent now gets the same captured-output failure file
    /// teardown steps have always had.
    ///
    /// Synchronous by design: phase steps are shell commands in a container
    /// (`AgentExec` is blocking), `poll_ci` waits between polls, and a
    /// publication retry sleeps. Callers on the async runtime run the whole
    /// phase inside `tokio::task::block_in_place`, which hands this worker's
    /// other tasks to the rest of the multi-threaded runtime first. Within
    /// it, blocking the thread stalls no other task, and the `on_failure`
    /// agent (async, like every agent launch) is driven with
    /// `Handle::block_on`, which `block_in_place` permits. A current-thread
    /// runtime cannot do this: `block_in_place` panics there, so the
    /// command layer and every test of this path use the multi-threaded
    /// runtime. Making the phase async end to end would mean async shell
    /// execution in every runtime backend.
    pub fn run_phase<S, F>(
        &mut self,
        kind: PhaseKind,
        steps: &[S],
        abort_flags: &[bool],
        on_failure_configs: &[Option<crate::data::workflow_definition::RemediationConfig>],
        container_for_step: F,
    ) -> Result<PhaseOutcome, EngineError>
    where
        S: PhaseStepSpec,
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        // Setup stops between steps on a cancel so the main phase never
        // starts. A teardown entered normally (the main phase already
        // finished) switches to cancelled cleanup on a cancel: its remaining
        // publishing steps are skipped and no remediation is launched.
        let options = PhaseRunOptions {
            resume: false,
            skip: Vec::new(),
            allow_remediation: true,
            observe_cancel: kind == PhaseKind::Setup,
        };
        self.run_phase_with(
            kind,
            steps,
            abort_flags,
            on_failure_configs,
            options,
            container_for_step,
        )
    }

    /// Teardown after a cancel: `PushBranch`, `CreatePullRequest` and `PollCi`
    /// entries are recorded `PhaseStepStatus::Skipped` and reported through
    /// `WorkflowFrontend::on_phase_step_skipped`; the remaining entries
    /// (`RunShell`, `RunScript`, `CommitChanges`) run in order with no
    /// `on_failure` remediation and without observing the cancel token (the run
    /// is already cancelled; cleanup must finish). `abort_flags` keep their
    /// meaning. Returns the phase outcome with `cancelled = true`.
    pub fn run_teardown_cancelled<F>(
        &mut self,
        steps: &[crate::data::workflow_definition::TeardownStep],
        abort_flags: &[bool],
        container_for_step: F,
    ) -> Result<PhaseOutcome, EngineError>
    where
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        let options = PhaseRunOptions {
            resume: false,
            skip: steps
                .iter()
                .map(|s| !Self::teardown_step_runs_when_cancelled(s))
                .collect(),
            allow_remediation: false,
            observe_cancel: false,
        };
        let mut outcome = self.run_phase_with(
            PhaseKind::Teardown,
            steps,
            abort_flags,
            &[],
            options,
            container_for_step,
        )?;
        outcome.cancelled = true;
        Ok(outcome)
    }

    /// Finish interrupted cancelled teardown without repeating terminal steps.
    pub fn resume_teardown_cancelled<F>(
        &mut self,
        steps: &[crate::data::workflow_definition::TeardownStep],
        abort_flags: &[bool],
        container_for_step: F,
    ) -> Result<PhaseOutcome, EngineError>
    where
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        self.run_phase_with(
            PhaseKind::Teardown,
            steps,
            abort_flags,
            &[],
            PhaseRunOptions {
                resume: true,
                skip: steps
                    .iter()
                    .map(|s| !Self::teardown_step_runs_when_cancelled(s))
                    .collect(),
                allow_remediation: false,
                observe_cancel: false,
            },
            container_for_step,
        )
    }

    /// Whether a teardown step still runs after a cancel. Nothing that
    /// publishes the cancelled work (a push, a pull request, waiting on CI
    /// for it) does; local cleanup does.
    pub fn teardown_step_runs_when_cancelled(
        step: &crate::data::workflow_definition::TeardownStep,
    ) -> bool {
        use crate::data::workflow_definition::TeardownStep;
        !matches!(
            step,
            TeardownStep::PushBranch { .. }
                | TeardownStep::CreatePullRequest { .. }
                | TeardownStep::PollCi { .. }
        )
    }

    /// The one phase runner behind [`Self::run_phase`] and
    /// [`Self::run_teardown_cancelled`]. A phase ended by an error (its state
    /// cannot be saved) leaves no step shown as running.
    fn run_phase_with<S, F>(
        &mut self,
        kind: PhaseKind,
        steps: &[S],
        abort_flags: &[bool],
        on_failure_configs: &[Option<crate::data::workflow_definition::RemediationConfig>],
        options: PhaseRunOptions,
        container_for_step: F,
    ) -> Result<PhaseOutcome, EngineError>
    where
        S: PhaseStepSpec,
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        use crate::data::workflow_state::PhaseStepStatus;

        let result = self.drive_phase(
            kind,
            steps,
            abort_flags,
            on_failure_configs,
            options,
            container_for_step,
        );
        if let Err(error) = &result {
            let running = self
                .state
                .phase_step_states(kind)
                .iter()
                .position(|step| matches!(step.status, PhaseStepStatus::Running));
            if let Some(index) = running {
                self.set_phase_step_failed(kind, index, &error.to_string());
            }
        }
        // A phase has no control board: a Ctrl-W made during it must not open
        // one over the first workflow step, which may be unattended by then.
        if let Some(requests) = self.engine_rx.as_mut() {
            while requests.try_recv().is_ok() {}
        }
        result
    }

    fn drive_phase<S, F>(
        &mut self,
        kind: PhaseKind,
        steps: &[S],
        abort_flags: &[bool],
        on_failure_configs: &[Option<crate::data::workflow_definition::RemediationConfig>],
        options: PhaseRunOptions,
        mut container_for_step: F,
    ) -> Result<PhaseOutcome, EngineError>
    where
        S: PhaseStepSpec,
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        use crate::data::workflow_state::PhaseStepStatus;

        debug_assert_eq!(
            kind,
            S::kind(),
            "run_phase called with a step type that belongs to the other phase"
        );

        let wi_ctx = self.work_item_context.as_ref();
        let steps: Vec<S> = steps.iter().map(|s| s.substitute(wi_ctx)).collect();

        self.state.current_phase = kind.workflow_phase();
        if options.resume {
            self.refresh_phase_states(kind, &steps);
        } else {
            self.reset_or_rebuild_phase_states(kind, &steps);
        }
        self.persist()?;

        let mut outcome = PhaseOutcome::default();
        for (idx, step) in steps.iter().enumerate() {
            if options.resume
                && matches!(
                    self.state.phase_step_states(kind)[idx].status,
                    PhaseStepStatus::Succeeded
                        | PhaseStepStatus::Skipped
                        | PhaseStepStatus::Failed { .. }
                )
            {
                continue;
            }
            // A shell step already executing finishes (its exec is a blocking
            // call); the cancel is honoured before the next one starts.
            if options.observe_cancel && self.cancel_requested() {
                outcome.cancelled = true;
                break;
            }

            let desc = self.state.phase_step_states(kind)[idx].description.clone();
            let abort = abort_flags.get(idx).copied().unwrap_or(false);

            // A cancel during teardown switches the rest of it to cancelled
            // cleanup: nothing that publishes the cancelled work starts, local
            // cleanup still runs (and launches no remediation, below).
            let cancelled_teardown = kind == PhaseKind::Teardown && self.cancel_requested();
            if cancelled_teardown {
                outcome.cancelled = true;
            }

            if options.skip.get(idx).copied().unwrap_or(false)
                || (cancelled_teardown && step.publishes())
            {
                self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Skipped;
                self.persist()?;
                self.frontend.on_phase_step_skipped(kind, &desc);
                continue;
            }

            // A PR cannot be opened for a push that failed earlier in this
            // teardown. In particular, gh reports an absent head branch as
            // "No commits between", which otherwise looks like indexing lag.
            if kind == PhaseKind::Teardown
                && step.creates_pull_request()
                && steps[..idx].iter().enumerate().any(|(push_idx, prior)| {
                    prior.pushes_branch()
                        && self.secondary_publication(kind, push_idx)
                            == self.secondary_publication(kind, idx)
                        && matches!(
                            self.state.phase_step_states(kind)[push_idx].status,
                            PhaseStepStatus::Failed { .. }
                        )
                })
            {
                let error = "an earlier push_branch step failed; fix the push before creating a pull request";
                if self.session.project().is_none()
                    && self.secondary_publication(kind, idx).is_none()
                {
                    self.msg_warning(format!("skipping {desc}: {error}"));
                    self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Skipped;
                    self.persist()?;
                    self.frontend.on_phase_step_skipped(kind, &desc);
                    continue;
                }
                self.set_phase_step_failed(kind, idx, error);
                self.persist()?;
                self.frontend.on_phase_step_failed(kind, &desc, 1, error);
                if self.secondary_publication(kind, idx).is_some() {
                    outcome.secondary_publication_failed = true;
                    continue;
                }
                outcome.any_failed = true;
                if abort {
                    outcome.aborted = true;
                    break;
                }
                continue;
            }

            self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Running;
            self.persist()?;

            self.frontend.on_phase_step_started(kind, &desc);

            let mut step_outcome =
                self.run_single_phase_step(kind, step, idx, &mut container_for_step);

            // No `on_failure` agent is ever launched once a cancel arrived.
            if step_outcome.failed
                && options.allow_remediation
                && !self.cancel_requested()
                && self.secondary_publication(kind, idx).is_none()
            {
                let rem = on_failure_configs
                    .get(idx)
                    .and_then(|c| c.as_ref())
                    .cloned();
                if let Some(rem_config) = rem {
                    // A fix for failing CI only counts once it is pushed.
                    let republish: Vec<(usize, &S)> = if step.poll_ci().is_some() {
                        steps[..idx]
                            .iter()
                            .enumerate()
                            .filter(|(index, s)| {
                                s.republishes_ci_fix()
                                    && self.secondary_publication(kind, *index).is_none()
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    step_outcome = self.run_phase_remediation(
                        kind,
                        &rem_config,
                        step,
                        idx,
                        step_outcome,
                        &republish,
                        &mut container_for_step,
                    );
                }
            }

            // A setup step (or its remediation) that failed after a cancel
            // arrived is part of the cancelled run, not a failure: the abort
            // policy must not fire, since that would suppress teardown.
            if step_outcome.failed && options.observe_cancel && self.cancel_requested() {
                outcome.cancelled = true;
                break;
            }

            if !step_outcome.failed {
                self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Succeeded;
                self.persist()?;
                self.frontend.on_phase_step_completed(kind, &desc);
            } else {
                let error = self.phase_step_failed_error(kind, idx);
                self.frontend.on_phase_step_failed(
                    kind,
                    &desc,
                    step_outcome.reported_exit_code(),
                    &error,
                );
                if self.secondary_publication(kind, idx).is_some() {
                    outcome.secondary_publication_failed = true;
                    continue;
                }
                outcome.any_failed = true;
                if abort || self.agent_not_stopped {
                    outcome.aborted = true;
                    // A setup abort stops the whole run: the main phase must
                    // not start and teardown must not run. Teardown is already
                    // the last phase, so an abort there needs no such flag.
                    if kind == PhaseKind::Setup {
                        self.abort_on_failure_triggered = true;
                    }
                    break;
                }
            }
        }

        // A cancel that arrived during the last teardown step still makes the
        // run cancelled: the command has not finished yet.
        if kind == PhaseKind::Teardown && self.cancel_requested() {
            outcome.cancelled = true;
        }

        // An aborted or cancelled setup did not finish: leaving
        // `setup_completed` false is what makes a resumed run re-run it, and
        // leaving `current_phase` at `Setup` keeps the run out of the main
        // phase. Teardown is terminal, so an abort there still records
        // completion and moves to `Done`.
        if !(outcome.aborted || outcome.cancelled) || kind == PhaseKind::Teardown {
            self.state.set_phase_completed(kind);
            self.state.current_phase = kind.next_workflow_phase();
        }
        self.persist()?;
        Ok(outcome)
    }

    /// Whether the teardown phase runs at all: after a successful workflow, or
    /// after a failed one only when the workflow asked for
    /// `teardown_on_failure`.
    pub fn teardown_applies(workflow_succeeded: bool, teardown_on_failure: bool) -> bool {
        workflow_succeeded || teardown_on_failure
    }

    /// Execute a shell command in a container for a phase step.
    /// Returns a [`PhaseStepOutcome`] carrying the failure flag and, on
    /// failure, the full captured stdout/stderr, which feeds the remediation
    /// agent's failure file.
    pub(super) fn run_shell_phase_step(
        &mut self,
        container: &dyn AgentExec,
        command: &str,
        env: Option<&std::collections::HashMap<String, String>>,
        kind: PhaseKind,
        idx: usize,
    ) -> PhaseStepOutcome {
        let result = match container.exec_streaming(command, env, &mut |line| {
            self.frontend
                .on_phase_step_output(kind, &self.redaction.redact(line));
        }) {
            Ok(mut r) => {
                r.stdout = self.redaction.redact(&r.stdout);
                r.stderr = self.redaction.redact(&r.stderr);
                r
            }
            Err(e) => {
                let error = self.redaction.redact(&e.to_string());
                self.set_phase_step_failed(kind, idx, &error);
                // The runtime never produced an ExecOutput, so stdout is empty
                // and stderr carries the launch error for the failure file.
                return PhaseStepOutcome::failed(String::new(), error);
            }
        };

        if result.exit_code != 0 {
            // The exit code travels in the outcome to `on_phase_step_failed`;
            // wording a failure (including one with nothing on stderr, as an
            // interactive run's never has) is the frontend's job (F-45).
            self.set_phase_step_failed(kind, idx, &result.stderr);
            let mut outcome =
                PhaseStepOutcome::exited(result.exit_code, result.stdout, result.stderr);
            outcome.full_transcript = container.failure_transcript();
            return outcome;
        }

        PhaseStepOutcome {
            stdout: result.stdout,
            stderr: result.stderr,
            ..PhaseStepOutcome::succeeded()
        }
    }

    /// Record a phase step as failed in the persisted state. Does NOT notify
    /// the frontend — terminal-failure notification (`on_phase_step_failed`)
    /// is fired by the outer phase loop only after any `on_failure`
    /// remediation is exhausted, so frontends don't see a misleading failure
    /// event when remediation succeeds.
    pub(super) fn set_phase_step_failed(&mut self, kind: PhaseKind, idx: usize, error: &str) {
        use crate::data::workflow_state::PhaseStepStatus;

        self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Failed {
            error: self.redaction.redact(error),
        };
        let _ = self.persist();
    }

    /// Read the last recorded error string for a failed phase step, or
    /// `"unknown error"` if the state isn't `Failed`.
    pub(super) fn phase_step_failed_error(&self, kind: PhaseKind, idx: usize) -> String {
        use crate::data::workflow_state::PhaseStepStatus;
        match self
            .state
            .phase_step_states(kind)
            .get(idx)
            .map(|s| &s.status)
        {
            Some(PhaseStepStatus::Failed { error }) => error.clone(),
            _ => "unknown error".to_string(),
        }
    }

    /// Execute a PollCi step natively. A failed outcome carries the recorded
    /// error as stderr and, when CI itself failed, the failed jobs, steps and
    /// log tails as stdout, so an on_failure agent sees what broke.
    pub(super) fn run_poll_ci_phase_step(
        &mut self,
        interval_secs: u32,
        max_retries: u32,
        kind: PhaseKind,
        idx: usize,
    ) -> PhaseStepOutcome {
        let git_root = self.session.git_root().to_path_buf();
        let poller = poll_ci::CiPoller::new(
            std::sync::Arc::new(crate::engine::git::GitEngine::new()),
            self.ci_token.clone(),
        )
        .with_destination(self.ci_destination.clone())
        .with_host_policy(self.ci_refused_binaries.clone(), self.redaction.clone());
        // The poller reports facts; the frontend draws them. The default
        // `report_ci_poll` writes the same narration this closure used to
        // compose (F-45).
        let result = poller.poll(&git_root, interval_secs, max_retries, |mut event| {
            if let crate::data::ci_poll_event::CiPollEvent::Failed { detail } = &mut event {
                *detail = self.redaction.redact(detail);
            }
            self.frontend.report_ci_poll(&event);
        });

        if let Err(e) = result {
            let error = self.redaction.redact(&e.to_string());
            self.set_phase_step_failed(kind, idx, &error);
            return poll_ci_failure_outcome(error, poller.take_failure(), &self.redaction);
        }

        PhaseStepOutcome::succeeded()
    }

    /// Execute a single phase step. Returns a [`PhaseStepOutcome`] carrying
    /// the failure flag and, on failure, the captured stdout/stderr (threaded
    /// to the remediation agent's failure file).
    pub(super) fn run_single_phase_step<S, F>(
        &mut self,
        kind: PhaseKind,
        step: &S,
        idx: usize,
        container_for_step: &mut F,
    ) -> PhaseStepOutcome
    where
        S: PhaseStepSpec,
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        if let Some((interval_secs, max_retries)) = step.poll_ci() {
            return self.run_poll_ci_phase_step(interval_secs, max_retries, kind, idx);
        }

        let (command, env) = step.to_shell_with(&self.step_command_options_for(kind, idx));
        let step_ref = PhaseStepRef {
            kind,
            index: idx,
            description: self.state.phase_step_states(kind)[idx].description.clone(),
        };
        let publication_binding = self.secondary_publication(kind, idx);
        let result = match container_for_step(&step_ref) {
            Ok(c) => {
                let mut result = self.run_shell_phase_step(&*c, &command, env.as_ref(), kind, idx);
                if kind == PhaseKind::Teardown
                    && step.creates_pull_request()
                    && publication_binding.is_none()
                {
                    // GitHub indexes a push asynchronously, so a pull request
                    // opened right after push_branch can briefly see the
                    // branch as identical to its base. Wait and try again.
                    for delay in PR_BRANCH_NOT_INDEXED_RETRY_DELAYS {
                        if !(result.failed && pr_branch_not_yet_indexed(&result))
                            || self.cancel_requested()
                        {
                            break;
                        }
                        self.msg_info(format!(
                            "GitHub has not indexed the pushed commits yet; retrying pull request creation in {}s...",
                            delay.as_secs()
                        ));
                        // Blocking is safe here: the phase runs inside the
                        // command layer's `block_in_place` (see `run_phase`).
                        std::thread::sleep(delay);
                        result = self.run_shell_phase_step(&*c, &command, env.as_ref(), kind, idx);
                    }
                    if !result.failed {
                        if let Some(url) = parse_gh_pr_create_output(&result.stdout) {
                            self.frontend.report_pull_request_created(&url);
                        }
                    }
                }
                result
            }
            Err(e) => {
                let error = self.redaction.redact(&e.to_string());
                self.set_phase_step_failed(kind, idx, &error);
                PhaseStepOutcome::failed(String::new(), error)
            }
        };
        if let Some(binding) = publication_binding {
            self.record_publication(
                binding,
                &result.stdout,
                result.failed.then_some(result.stderr.as_str()),
            );
        }
        result
    }

    /// Run on_failure remediation for a phase step. Returns the outcome of
    /// the last retry: succeeded if remediation fixed the step, otherwise the
    /// final failure (with its exit code). With no attempt made, `failure`
    /// comes back unchanged.
    ///
    /// `failure` is the outcome that triggered this remediation. Each retry that fails again overwrites the failure file
    /// with its own fresh output, so the agent always sees the most recent
    /// failure.
    ///
    /// `republish` lists the phase's earlier commit and push steps when the
    /// remediated step is `poll_ci`. They run again after each agent attempt
    /// so the fix is on the remote before CI is polled again.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_phase_remediation<S, F>(
        &mut self,
        kind: PhaseKind,
        config: &crate::data::workflow_definition::RemediationConfig,
        step: &S,
        idx: usize,
        failure: PhaseStepOutcome,
        republish: &[(usize, &S)],
        container_for_step: &mut F,
    ) -> PhaseStepOutcome
    where
        S: PhaseStepSpec,
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        use crate::data::workflow_state::PhaseStepStatus;

        let desc = self.state.phase_step_states(kind)[idx].description.clone();
        if step.poll_ci().is_some() && !republish.iter().any(|(_, s)| s.pushes_branch()) {
            self.msg_warning(
                "on_failure for poll_ci: no push_branch step precedes it, so a fix cannot \
                 reach CI; add commit_changes and push_branch before poll_ci",
            );
        }
        let mut last = failure;
        for attempt in 1..=config.max_attempts {
            if self.cancel_requested() {
                break;
            }
            self.msg_info(format!(
                "Step failed — launching on_failure agent (attempt {attempt}/{})...",
                config.max_attempts,
            ));

            self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Remediating {
                attempt,
                of: config.max_attempts,
            };
            let _ = self.persist();
            // The failed attempt's view ends before the agent takes the
            // window, in event order (#126).
            self.frontend
                .on_phase_step_attempt_failed(kind, &desc, last.reported_exit_code());
            self.frontend
                .on_phase_step_fixing(kind, &desc, attempt, config.max_attempts);

            self.launch_on_failure_agent(
                config,
                Some((kind, idx)),
                Some(PhaseFailureContext {
                    kind,
                    step_name: &desc,
                    stdout: &last.stdout,
                    stderr: &last.stderr,
                    full_transcript: last.full_transcript.as_deref(),
                }),
            );

            // The agent was stopped by a cancel: do not retry the step.
            if self.cancel_requested() {
                self.set_phase_step_failed(kind, idx, "cancelled during on_failure remediation");
                break;
            }
            // The agent could not be stopped and may still be changing the
            // workspace: nothing else starts there.
            if self.agent_not_stopped {
                self.set_phase_step_failed(kind, idx, "the on_failure agent could not be stopped");
                break;
            }

            if !republish.is_empty() {
                let failed_jobs = last.ci_failed_jobs.clone();
                self.republish_ci_fix(kind, republish, &failed_jobs, container_for_step);
            }

            self.state.phase_step_states_mut(kind)[idx].status = PhaseStepStatus::Running;
            let _ = self.persist();
            // The retry is a new run of the step: frontends title and select
            // its view as they did the first attempt's.
            self.frontend.on_phase_step_started(kind, &desc);

            let outcome = self.run_single_phase_step(kind, step, idx, container_for_step);
            if !outcome.failed {
                self.msg_info(format!(
                    "on_failure remediation succeeded on attempt {attempt}"
                ));
                return outcome;
            }
            // Retain the freshest failure so the next attempt's file reflects
            // this retry, not the original failure.
            last = outcome;

            if attempt == config.max_attempts {
                self.msg_warning(format!(
                    "on_failure exhausted all {} attempts; step fully failed",
                    config.max_attempts,
                ));
            }
        }

        last
    }

    /// Re-run the phase's earlier commit_changes and push_branch steps after
    /// an on_failure agent worked on a failed `poll_ci`, so the fix reaches
    /// the remote before CI is polled again. Each runs in its own step's
    /// container with that step's grants. The earlier steps' recorded
    /// statuses are left alone; a failure here is a warning, and the poll
    /// that follows reports whether CI passed. The commit message names the
    /// `failed_jobs` the fix is for.
    pub(super) fn republish_ci_fix<S, F>(
        &mut self,
        kind: PhaseKind,
        steps: &[(usize, &S)],
        failed_jobs: &[String],
        container_for_step: &mut F,
    ) where
        S: PhaseStepSpec,
        F: FnMut(&PhaseStepRef) -> Result<Box<dyn AgentExec>, EngineError>,
    {
        self.msg_info("Committing and pushing the on_failure agent's CI fix...");
        for (index, step) in steps {
            let options = self.step_command_options_for(kind, *index);
            let (command, env) = match step.for_ci_fix(failed_jobs) {
                Some(fix_step) => fix_step.to_shell_with(&options),
                None => step.to_shell_with(&options),
            };
            let step_ref = PhaseStepRef {
                kind,
                index: *index,
                description: self.state.phase_step_states(kind)[*index]
                    .description
                    .clone(),
            };
            // Each publication command is its own titled, then closed, run of
            // the step's window, in event order (#126): never an untitled
            // window, and never left open for the retry to replace unseen.
            self.frontend
                .on_phase_step_started(kind, &step_ref.description);
            let frontend = &mut self.frontend;
            let redaction = &self.redaction;
            let result = container_for_step(&step_ref).and_then(|c| {
                c.exec_streaming(&command, env.as_ref(), &mut |line| {
                    frontend.on_phase_step_output(kind, &redaction.redact(line));
                })
            });
            let (error, exit_code) = match result {
                Ok(out) if out.exit_code == 0 => {
                    self.frontend
                        .on_phase_step_completed(kind, &step_ref.description);
                    continue;
                }
                Ok(out) => (
                    format!("exit {}: {}", out.exit_code, out.stderr.trim()),
                    out.exit_code,
                ),
                Err(e) => (e.to_string(), 1),
            };
            self.frontend
                .on_phase_step_attempt_failed(kind, &step_ref.description, exit_code);
            let error = self.redaction.redact(&error);
            self.msg_warning(format!(
                "{} failed while publishing the CI fix: {error}",
                step_ref.description
            ));
            return;
        }
    }

    /// The command options (push auth, remote) recorded for one phase step.
    fn step_command_options_for(&self, kind: PhaseKind, idx: usize) -> StepCommandOptions {
        self.step_command_options
            .iter()
            .find(|((phase, index), _)| *phase == kind && *index == idx)
            .map(|(_, options)| options.clone())
            .unwrap_or_default()
    }

    /// Launch the on_failure agent container and wait for it to complete.
    /// The agent's own exit code is ignored — only the subsequent retry
    /// determines success.
    ///
    /// When `failure` is `Some` (teardown remediation), the failed command's
    /// stdout/stderr are written to a file mounted into the agent's container
    /// and a preamble pointing the agent at that file is prepended to the
    /// remediation prompt (Feature B). Setup remediation passes `None`.
    pub(super) fn launch_on_failure_agent(
        &mut self,
        config: &crate::data::workflow_definition::RemediationConfig,
        entry: Option<(PhaseKind, usize)>,
        failure: Option<PhaseFailureContext<'_>>,
    ) {
        // Owned so it does not hold a borrow on `self.workflow` across the
        // `&mut self` call to `prepare_phase_failure_file` below.
        // The documented precedence: its own, the workflow's, then the
        // invocation's configured agent (claude when nothing names one).
        let default = self.effective_config.agent();
        let agent_name_str = self
            .workflow
            .remediation_agent(config, default.as_deref())
            .to_string();
        let model = config
            .model
            .as_deref()
            .or(self.workflow.model.as_deref())
            .map(|s| s.to_string())
            .or_else(|| self.effective_config.model());

        let agent_name = match crate::data::session::AgentName::new(&agent_name_str) {
            Ok(a) => a,
            Err(e) => {
                self.msg_warning(format!("on_failure: invalid agent name: {e}"));
                return;
            }
        };

        // Feature B: capture the failed command's output into a file the agent
        // can read, and (when needed) an extra read-only mount. A write failure
        // degrades gracefully — the agent still launches, just without the hint.
        let artifacts = failure
            .as_ref()
            .and_then(|f| self.prepare_phase_failure_file(f));

        let substitution = crate::data::workflow_prompt_template::substitute_prompt(
            &config.prompt,
            self.work_item_context.as_ref(),
        );
        for warning in substitution.warnings {
            self.msg_warning(warning);
        }
        let prompt = match &artifacts {
            Some(a) => a.prepend_preamble(&substitution.rendered),
            None => substitution.rendered,
        };
        let command_mounts = artifacts
            .as_ref()
            .and_then(|a| a.extra_overlay.clone())
            .into_iter()
            .collect();

        // Countdown label: say which phase step this agent is fixing.
        let label = match &failure {
            Some(f) => format!("on_failure: {}", f.step_name),
            None => "on_failure".to_string(),
        };
        // The agent repairs one entry: it gets that entry's working directory
        // and mounted repositories, never the full project set.
        let (repo, repos) = match entry {
            Some((PhaseKind::Setup, i)) => self
                .workflow
                .setup
                .get(i)
                .map(|e| (e.repo.clone(), e.repos.clone()))
                .unwrap_or_default(),
            Some((PhaseKind::Teardown, i)) => self
                .workflow
                .teardown
                .get(i)
                .map(|e| (e.repo.clone(), e.repos.clone()))
                .unwrap_or_default(),
            None => (None, None),
        };
        let spec = RemediationAgentSpec {
            label,
            prompt,
            agent: agent_name,
            model,
            extra_overlays: None,
            command_mounts,
            repo,
            repos,
        };
        let session = self.session.clone();
        // Safe only because the phase runs inside the command layer's
        // `block_in_place` on the multi-threaded runtime (see `run_phase`).
        let handle = tokio::runtime::Handle::current();
        match handle.block_on(self.run_remediation_agent(&session, spec)) {
            Ok(exit_code) => {
                tracing::info!(exit_code, "on_failure agent completed (exit code ignored)");
            }
            Err(RemediationAgentError::Launch(e)) => {
                self.msg_warning(format!("on_failure: failed to launch agent: {e}"));
            }
            Err(RemediationAgentError::Execution(e)) => {
                self.msg_warning(format!("on_failure: agent execution error: {e}"));
            }
        }
    }

    /// Launch `spec` as an agent container through the engine's agent
    /// factory, mounted for `session`, and wait for it: the `on_failure`
    /// remediation agent of a phase step, or the merge-fix agent the command
    /// layer runs after a failed worktree merge-back. The agent runs in a
    /// container exactly like a workflow step — never on the host. Under
    /// yolo a stuck agent gets the usual countdown. Returns the agent's exit
    /// code.
    ///
    /// Async on purpose: the command layer awaits it directly. The sync
    /// `launch_on_failure_agent` wrapper `block_on`s it, which is only legal
    /// inside the `block_in_place` that wraps every `run_phase` caller.
    pub async fn run_remediation_agent(
        &mut self,
        session: &Session,
        spec: RemediationAgentSpec,
    ) -> Result<i32, RemediationAgentError> {
        let synthetic_step = WorkflowStep {
            settings_profile: None,
            name: "__on_failure__".to_string(),
            depends_on: Vec::new(),
            prompt_template: spec.prompt,
            agent: Some(spec.agent.as_str().to_string()),
            model: spec.model.clone(),
            overlays: spec.extra_overlays,
            abort_on_failure: false,
            read_only_workspace: false,
            repo: spec.repo,
            repos: spec.repos,
        };

        let phase = match self.state.current_phase {
            crate::data::workflow_state::WorkflowPhase::Setup => "Setup",
            crate::data::workflow_state::WorkflowPhase::Main => "Main",
            crate::data::workflow_state::WorkflowPhase::Teardown => "Teardown",
            crate::data::workflow_state::WorkflowPhase::Done => "Merge",
        };
        let runtime = WorkflowRuntimeContext {
            command_mounts: spec.command_mounts,
            step_agent: spec.agent.clone(),
            step_model: spec.model.clone(),
            git_root: session.git_root().to_path_buf(),
            session_id: session.id(),
            workflow_invocation_id: self.state.invocation_id,
            workflow_step_info: self
                .build_workflow_step_info(&format!("{phase} remediation: {}", spec.label)),
            // An `on_failure` remediation runs while its phase is current; the
            // merge-fix agent runs after the workflow is done, at merge-back.
            source: EventSource::phase(match self.state.current_phase {
                crate::data::workflow_state::WorkflowPhase::Setup => EventSourcePhase::Setup,
                crate::data::workflow_state::WorkflowPhase::Main => EventSourcePhase::Main,
                crate::data::workflow_state::WorkflowPhase::Teardown => EventSourcePhase::Teardown,
                crate::data::workflow_state::WorkflowPhase::Done => EventSourcePhase::Merge,
            }),
        };

        // Same pre-launch notification main steps get (mod.rs `launch_step`).
        // Frontends rely on it to prepare per-container state — the TUI
        // recreates its AgentIo channels here; skipping it would make the
        // factory's `take_io` find no channels and fail.
        self.frontend.report_step_interactive_launch(
            &synthetic_step,
            spec.agent.as_str(),
            spec.model.as_deref(),
        );

        let execution = self
            .agent_factory
            .execution_for_rendered_step(&synthetic_step, session, &runtime)
            .await
            .map_err(RemediationAgentError::Launch)?;

        self.wait_on_failure_agent(execution, &spec.label)
            .await
            .map_err(RemediationAgentError::Execution)
    }

    /// The last successfully launched workflow step's identity, independent
    /// of UI focus. In a parallel group, launch order is source order; the
    /// last launched member supplies repair defaults. `None` when no step launched in this
    /// engine, e.g. a resumed run with every step already done.
    pub fn last_step_agent(&self) -> Option<AgentName> {
        self.last_launched_identity
            .as_ref()
            .map(|(agent, _)| agent.clone())
    }

    /// The model the most recently launched workflow step resolved to.
    pub fn last_step_model(&self) -> Option<String> {
        self.last_launched_identity
            .as_ref()
            .and_then(|(_, model)| model.clone())
    }

    /// Wait for an `on_failure` agent to finish. Under `--yolo` (which
    /// `--dynamic` implies) a stuck agent gets the same yolo countdown a
    /// workflow step does. Under yolo, and in any run nobody attends, its OSC
    /// 7501 reports get the same `yolo_countdown_*` hooks and execution-scoped
    /// [`CompletionArm`](super::program_status::CompletionArm) a step gets:
    /// a `done` arms only after the agent was seen working, and Esc or Ctrl-W
    /// dismisses that transition only (the agent keeps running). A Ctrl-W
    /// made before the countdown started is not such a dismissal. Fresh
    /// output cancels a silence countdown, and expiry stops the agent and
    /// reaps it before the failed phase step is retried. An external cancel
    /// stops the agent (its `CancelHandle` and `stop_agent`) and returns
    /// `KILLED_EXIT_CODE`; the caller then sees `cancel_requested()` and
    /// skips the retry.
    ///
    /// Every way out reports the agent's container as exited, so a frontend
    /// finishes this attempt's view before the retried step takes the window.
    async fn wait_on_failure_agent(
        &mut self,
        mut exec: AgentExecution,
        label: &str,
    ) -> Result<i32, EngineError> {
        use crate::engine::agent_runtime::execution::KILLED_EXIT_CODE;

        let cancel = self.cancel.clone();
        // This attempt's own completion rule; never shared with another.
        let mut watch = RemediationWatch {
            agent: Some((
                format!("'{label}'"),
                exec.handle().clone(),
                exec.cancel_handle(),
            )),
            arm: super::program_status::CompletionArm::new(),
            last_report: None,
            tracker: exec.program_status_tracker(),
        };
        // The window always follows this attempt. Its events are acted on
        // under yolo, and whenever nobody attends the run: the agent's own
        // reports then end its wait, never a person. An attended run without
        // yolo leaves the agent to its user.
        let events = frontend::watch_sequential_agent(self.frontend.as_mut(), &exec);
        let attended = !self.non_interactive && self.frontend.supports_interactive_recovery();
        let mut stuck_rx = (self.yolo || !attended).then_some(events);

        let (wait_tx, mut wait_rx) =
            tokio::sync::oneshot::channel::<Result<AgentExitInfo, EngineError>>();
        let factory = self.agent_factory.clone();
        tokio::spawn(async move {
            let result = exec.wait().await;
            factory
                .execution_finished(exec.handle().clone(), succeeded(&result))
                .await;
            let _ = wait_tx.send(result);
        });

        loop {
            tokio::select! {
                biased;
                result = &mut wait_rx => {
                    let result = result
                        .map_err(|_| EngineError::Other("on_failure wait task dropped unexpectedly".into()))?;
                    return self.on_failure_agent_exited(result);
                }
                _ = cancel.cancelled() => {
                    self.msg_warning(format!("Cancel requested; stopping '{label}'"));
                    self.stop_agents(watch.agent.take().into_iter().collect()).await;
                    self.frontend.report_container_exited(KILLED_EXIT_CODE);
                    return Ok(KILLED_EXIT_CODE);
                }
                // Setup and teardown have no control board, so a Ctrl-W made
                // while no countdown runs is dropped here, before the events
                // below (the select is biased). Left queued, it would be
                // read by the next countdown as the user dismissing it
                // (#145). Ctrl-W on a running countdown still cancels it.
                Some(_) = Self::recv_engine(&mut self.engine_rx) => continue,
                Some(event) = Self::recv_stuck(&mut stuck_rx) => {
                    match event {
                        StuckEvent::Stuck if self.yolo || watch.last_report.is_some() => {}
                        // Silence alone says nothing about an agent that never
                        // reports: without yolo it may be busy with a long,
                        // quiet command, and it exits by itself.
                        StuckEvent::Stuck => continue,
                        StuckEvent::Reported(status) => {
                            if let Some(code) = self
                                .remediation_reported(label, status, &mut watch, &mut wait_rx, &mut stuck_rx)
                                .await?
                            {
                                return Ok(code);
                            }
                            continue;
                        }
                        StuckEvent::Unstuck | StuckEvent::StartupGraceExpired => continue,
                    }
                    self.msg_warning(format!("'{label}' appears stuck (no output)"));
                    match self
                        .drive_yolo_countdown(label, &mut wait_rx, &mut stuck_rx, false)
                        .await?
                    {
                        MidStepYoloResult::StepCompleted(result) => {
                            return self.on_failure_agent_exited(result);
                        }
                        MidStepYoloResult::Advanced => {
                            self.msg_info(format!("Yolo auto-advancing past '{label}'"));
                            return self.reap_on_failure_agent(&mut watch, &mut wait_rx).await;
                        }
                        // There is no control board during setup/teardown, so
                        // Ctrl-W only cancels the countdown, like Esc.
                        MidStepYoloResult::Cancelled
                        | MidStepYoloResult::ShowControlBoard
                        | MidStepYoloResult::Recovered => continue,
                        MidStepYoloResult::Reported(status) => {
                            if let Some(code) = self
                                .remediation_reported(label, status, &mut watch, &mut wait_rx, &mut stuck_rx)
                                .await?
                            {
                                return Ok(code);
                            }
                        }
                    }
                }
            }
        }
    }

    /// The `on_failure` agent's container exited on its own: finish its view
    /// and hand back its exit code.
    fn on_failure_agent_exited(
        &mut self,
        result: Result<AgentExitInfo, EngineError>,
    ) -> Result<i32, EngineError> {
        let code = result.as_ref().map(|e| e.exit_code).unwrap_or(-1);
        self.frontend.report_container_exited(code);
        result.map(|e| e.exit_code)
    }

    /// Stop the `on_failure` agent after a countdown expired and wait
    /// (bounded) for it to be reaped, so the failed phase step is never
    /// retried while the agent's container still runs. Reports the exit
    /// with its real code when the runtime confirms it. An error means the
    /// agent may still be running, so the phase must not go on.
    async fn reap_on_failure_agent(
        &mut self,
        watch: &mut RemediationWatch,
        wait_rx: &mut tokio::sync::oneshot::Receiver<Result<AgentExitInfo, EngineError>>,
    ) -> Result<i32, EngineError> {
        use crate::engine::agent_runtime::execution::KILLED_EXIT_CODE;
        let stopped = self.stop_agents(watch.agent.take().into_iter().collect());
        if let Err(e) = stopped.await.into_iter().collect::<Result<(), _>>() {
            self.frontend.report_container_exited(KILLED_EXIT_CODE);
            return Err(e);
        }
        let code = match tokio::time::timeout(super::program_status::KILL_WAIT_LIMIT, wait_rx).await
        {
            Ok(Ok(Ok(exit))) => exit.exit_code,
            Ok(Ok(Err(_))) | Ok(Err(_)) => KILLED_EXIT_CODE,
            Err(_) => {
                self.msg_warning(
                    "on_failure agent did not stop in time; retrying the step anyway".to_string(),
                );
                KILLED_EXIT_CODE
            }
        };
        self.frontend.report_container_exited(code);
        Ok(code)
    }

    /// An `on_failure` agent reported its status (WI 0141; only watched under
    /// yolo or with nobody attending, like silence). Its exit code is ignored
    /// and the failed phase step is retried afterwards, so every countdown's expiry just stops the agent:
    /// `done` hands the step back sooner, and a problem the agent cannot get
    /// past never holds the phase forever. A `blocked` agent with a user
    /// present waits for them. The attempt's `watch` applies the same
    /// completion rule as a step slot. Returns the exit code to finish with,
    /// or `None` to keep waiting on the agent.
    async fn remediation_reported(
        &mut self,
        label: &str,
        status: Option<crate::data::program_status::EffectiveStatus>,
        watch: &mut RemediationWatch,
        wait_rx: &mut tokio::sync::oneshot::Receiver<Result<AgentExitInfo, EngineError>>,
        stuck_rx: &mut Option<tokio::sync::broadcast::Receiver<StuckEvent>>,
    ) -> Result<Option<i32>, EngineError> {
        use crate::engine::workflow::program_status::{
            is_completion_response, tracker_working_epoch, AgentCountdownEnd, ReportAdmission,
            ReportedResponse,
        };
        let mut status = status;
        loop {
            watch.last_report = status.clone();
            self.frontend.report_agent_status(label, status.as_ref());
            let epoch = tracker_working_epoch(watch.tracker.as_ref());
            let admission = watch.arm.admit(status.as_ref(), epoch);
            let response = self.reported_response(status.as_ref());
            let withheld = match admission {
                ReportAdmission::Act => false,
                ReportAdmission::DismissedRepeat => {
                    matches!(response, ReportedResponse::Countdown(_))
                }
                ReportAdmission::BeforeWorking => is_completion_response(response),
            };
            if withheld {
                return Ok(None);
            }
            if let Some(s) = &status {
                self.narrate_report(label, s, response);
            }
            let ReportedResponse::Countdown(kind) = response else {
                // Resume / needs-you: keep waiting. (Boards are never shown
                // during setup/teardown, and an attended run without yolo
                // never watches the agent.)
                return Ok(None);
            };
            match self
                .drive_agent_countdown(label, kind, wait_rx, stuck_rx, None, false)
                .await?
            {
                AgentCountdownEnd::Exited(result) => {
                    return self.on_failure_agent_exited(result).map(Some);
                }
                AgentCountdownEnd::Expired => {
                    self.msg_info(format!("Stopping '{label}' after its reported status"));
                    return self.reap_on_failure_agent(watch, wait_rx).await.map(Some);
                }
                AgentCountdownEnd::Cancelled | AgentCountdownEnd::ShowControlBoard => {
                    // Esc or Ctrl-W dismisses this transition only.
                    let epoch = tracker_working_epoch(watch.tracker.as_ref());
                    watch.arm.dismiss(kind, watch.last_report.as_ref(), epoch);
                    return Ok(None);
                }
                AgentCountdownEnd::Resumed => return Ok(None),
                AgentCountdownEnd::Superseded(next) => status = next,
            }
        }
    }

    /// Whether this workflow declares a writable `context(workflow)` overlay.
    ///
    /// When true, `~/.awman/context/workflows/{invocation}/` is already mounted
    /// read-write at `/awman/context/workflow` in every agent container, so the
    /// teardown-failure file can be written there directly. A read-only
    /// (`context(workflow:ro)`) declaration returns `false` so the ephemeral
    /// read-only remediation mount is used instead (Feature B edge case).
    ///
    /// The command layer overrides this after merging config/env/CLI/workflow
    /// overlays, so this reflects the active context overlay set.
    pub(super) fn workflow_context_overlay_writable(&self) -> bool {
        matches!(
            self.workflow_context_permission,
            Some(OverlayPermission::ReadWrite)
        )
    }

    /// Write the teardown-failure output file and resolve its mount, returning
    /// the artifacts needed to point the remediation agent at it. Returns
    /// `None` on any failure (directory or file write) after logging a
    /// warning — remediation then proceeds without the file hint, never
    /// aborting (Feature B edge cases).
    pub(super) fn prepare_phase_failure_file(
        &mut self,
        failure: &PhaseFailureContext<'_>,
    ) -> Option<PhaseFailureArtifacts> {
        use crate::data::fs::context_dirs::{validate_context_path, ContextDirResolver};

        let resolver = match ContextDirResolver::from_env(self.session.env()) {
            Ok(r) => r,
            Err(e) => {
                self.msg_warning(format!(
                    "on_failure: could not resolve context directory, launching agent without \
                     failure output: {e}"
                ));
                return None;
            }
        };

        // The host directory is deterministic for this invocation whether or
        // not context(workflow) is declared — always the workflow context dir.
        let host_dir = resolver.workflow_dir(self.state.invocation_id);

        // Decide the container-visible location. When context(workflow) is
        // active and writable the directory is already mounted read-write at
        // /awman/context/workflow; otherwise mount the (ephemeral) directory
        // read-only at /awman/remediation.
        let use_writable_workflow_overlay = self.workflow_context_overlay_writable();
        let container_path: &'static str = if use_writable_workflow_overlay {
            PHASE_FAILURE_OVERLAY_CONTAINER_PATH
        } else {
            PHASE_FAILURE_EPHEMERAL_CONTAINER_PATH
        };

        // Create the directory (idempotent when the overlay already exists).
        if let Err(e) = std::fs::create_dir_all(&host_dir) {
            self.msg_warning(format!(
                "on_failure: could not create directory {}, launching agent without failure \
                 output: {e}",
                host_dir.display()
            ));
            return None;
        }

        // Security: the resolved path must stay under ~/.awman/context/.
        if let Err(e) = validate_context_path(resolver.awman_home(), &host_dir) {
            self.msg_warning(format!(
                "on_failure: refusing to write failure output outside the context root: {e}"
            ));
            return None;
        }

        let sanitized = sanitize_step_name_for_filename(failure.step_name);
        let filename = format!("{}-failure-{sanitized}.txt", failure.kind.label());
        let file_path = host_dir.join(&filename);
        let write_result = (|| -> Result<(), crate::data::error::DataError> {
            // Every retry replaces this entry atomically; never follow an agent-planted link.
            let staging = host_dir.join(format!(".failure-{}.tmp", uuid::Uuid::new_v4()));
            let mut output = crate::data::fs::private_files::create_private_file_new(&staging)?;
            let result = (|| -> std::io::Result<()> {
                use std::io::Write;
                if let Some(path) = failure.full_transcript {
                    writeln!(
                        output,
                        "# {} — complete phase transcript\n",
                        failure.step_name
                    )?;
                    let input = crate::data::fs::private_files::open_private_file(path)
                        .map_err(std::io::Error::other)?;
                    let mut reader = crate::engine::auth::redaction::RedactedReader::new(
                        input,
                        self.redaction.clone(),
                    );
                    std::io::copy(&mut reader, &mut output)?;
                } else {
                    output.write_all(
                        self.redaction
                            .redact(&format_phase_failure_file(
                                failure.step_name,
                                failure.stdout,
                                failure.stderr,
                            ))
                            .as_bytes(),
                    )?;
                }
                output.sync_all()
            })();
            if let Err(error) = result {
                let _ = std::fs::remove_file(&staging);
                return Err(crate::data::error::DataError::io(&staging, error));
            }
            std::fs::rename(&staging, &file_path)
                .map_err(|e| crate::data::error::DataError::io(&file_path, e))?;
            Ok(())
        })();
        if let Err(e) = write_result {
            self.msg_warning(format!(
                "on_failure: could not write failure output to {}, launching agent without it: {e}",
                file_path.display()
            ));
            return None;
        }

        let extra_overlay = if use_writable_workflow_overlay {
            None
        } else {
            let (host, container) =
                if self.workflow_context_permission == Some(OverlayPermission::ReadOnly) {
                    (
                        file_path,
                        format!("{PHASE_FAILURE_EPHEMERAL_CONTAINER_PATH}/{filename}"),
                    )
                } else {
                    (host_dir, PHASE_FAILURE_EPHEMERAL_CONTAINER_PATH.to_string())
                };
            Some(crate::data::config::overlays::DirectorySpec {
                host: host.to_string_lossy().into_owned(),
                container,
                permission: OverlayPermission::ReadOnly,
            })
        };

        Some(PhaseFailureArtifacts {
            kind: failure.kind,
            container_path,
            filename,
            step_name: failure.step_name.to_string(),
            extra_overlay,
        })
    }
}

/// Waits between create_pull_request attempts while GitHub catches up with a
/// push.
const PR_BRANCH_NOT_INDEXED_RETRY_DELAYS: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(3),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(15),
];

/// `gh pr create` can report "No commits between" while GitHub indexes a
/// push. The same message also accompanies invalid or absent refs, which
/// cannot be fixed by waiting. An interactive run merges stderr into stdout.
fn pr_branch_not_yet_indexed(outcome: &PhaseStepOutcome) -> bool {
    const MARKER: &str = "No commits between";
    let output = format!("{}\n{}", outcome.stderr, outcome.stdout);
    output.contains(MARKER)
        && ![
            "Head sha can't be blank",
            "Base sha can't be blank",
            "Head ref must be a branch",
            "Base ref must be a branch",
        ]
        .iter()
        .any(|invalid_ref| output.contains(invalid_ref))
}

/// gh prints the created PR URL on stdout. This parser is used only by the
/// create_pull_request teardown step, never by general output handling.
fn parse_gh_pr_create_output(output: &str) -> Option<String> {
    output.lines().rev().map(str::trim).find_map(|line| {
        let url = reqwest::Url::parse(line).ok()?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let parts: Vec<_> = url.path_segments()?.collect();
        (parts.len() == 4
            && !parts[0].is_empty()
            && !parts[1].is_empty()
            && parts[2] == "pull"
            && parts[3].parse::<u64>().is_ok_and(|n| n > 0))
        .then(|| line.to_string())
    })
}

/// What poll_ci hands its on_failure agent when CI did not end green.
///
/// `failure` is the CI report the poller recorded, which exists only when a
/// CI run actually concluded with a failure. Every other poll error (no run
/// found, attempts exhausted, a GitHub/remote error) has no CI report, and
/// stdout says so explicitly instead of passing an empty report that reads
/// as "CI failed with no output". The poll error itself is always stderr.
pub(super) fn poll_ci_failure_outcome(
    error: String,
    failure: Option<poll_ci::CiFailure>,
    redaction: &RedactionSet,
) -> PhaseStepOutcome {
    match failure {
        Some(failure) => PhaseStepOutcome {
            ci_failed_jobs: failure.failed_jobs,
            ..PhaseStepOutcome::failed(redaction.redact(&failure.report), error)
        },
        None => PhaseStepOutcome::failed(NO_CI_FAILURE_REPORT.to_string(), error),
    }
}

/// poll_ci's stdout when the poll failed without a failed CI run to report.
const NO_CI_FAILURE_REPORT: &str =
    "poll_ci recorded no failed CI run for this commit, so there are no failed jobs or log \
     tails to show; the error below is why the poll stopped.";

/// One `on_failure` attempt's report state: its own completion rule, its
/// latest report (what a dismissal is for) and its tracker. Created per
/// attempt, so a later attempt never inherits an earlier one's dismissal.
struct RemediationWatch {
    /// What to stop the agent with (`stop_agents`), until it is stopped.
    agent: Option<(String, AgentHandle, Option<CancelHandle>)>,
    arm: super::program_status::CompletionArm,
    last_report: Option<crate::data::program_status::EffectiveStatus>,
    tracker: Option<crate::engine::agent_runtime::program_status::SharedProgramStatusTracker>,
}
