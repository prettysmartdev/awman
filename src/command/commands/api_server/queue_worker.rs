//! Queue worker — claims commands from the SQLite queue and executes them.

mod recovered_push;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::cancel::TokenRegistry;
use super::event_bus::EventBus;
use super::owned_runtime::CommandContainers;
use super::push_back::{
    capture_baseline, publish_after_success, PushBackContext, PushBackError, PushBackOutcome,
    PushEventSink,
};
use super::runtime::ApiSessionLifecycle;
use crate::command::daemon_api::session_snapshots::SessionSnapshotWork;
use crate::command::dispatch::{CommandOutcome, Dispatch, Engines};
use crate::command::error::CommandError;
use crate::command::session_leases::{cancelled_by_lease, SessionLeases};
use crate::data::api_lifecycle_store::CommandLifecycleStore;
use crate::data::command_cleanups::{CleanupReason, CommandCleanupStore};
use crate::data::command_status::{CancelReason, CancelRequest, CommandCompletion, CommandStatus};
use crate::data::execution_event::{
    CommandStatusKind, EventPayload, PhaseStatusKind, StepStatusKind, FIRST_ATTEMPT,
};
use crate::data::fs::api_command_log::{CommandLogWriter, CommandStateWriter, ResultContributions};
use crate::data::fs::api_db::{
    failure_codes, CommandFailure, CommandRecord, CommandResult, FailedStepPhase, SessionRecord,
    SqliteSessionStore,
};
use crate::data::fs::api_paths::ApiPaths;
use crate::data::ids::CommandId;
use crate::data::push_recovery::SavedPushBaseline;
use crate::data::session_manager::SessionManager;
use crate::engine::agent_runtime::StopRequest;
use crate::engine::lease::LeaseFence;

const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded row-write attempts for one completion; the sidecar covers the rest.
const COMPLETION_WRITE_ATTEMPTS: usize = 3;
const COMPLETION_WRITE_RETRY_DELAY: Duration = Duration::from_millis(100);
/// How soon a teardown notices that its session has another owner, and what
/// one try to end its containers may take then.
const LEASE_END_POLL: Duration = Duration::from_millis(100);
const LEASE_END_KILL_BUDGET: Duration = Duration::from_secs(2);

pub(crate) use recovered_push::CloneAccess;

pub(crate) async fn wait_for_output_drains(event_bus: &EventBus, command_id: &str) {
    if !event_bus.wait_output_drained(OUTPUT_DRAIN_TIMEOUT).await {
        tracing::warn!(
            command_id = %command_id,
            timeout_seconds = OUTPUT_DRAIN_TIMEOUT.as_secs(),
            "output drain did not finish; trailing agent output may be missing"
        );
        event_bus.close_output_drains();
        // Closing the receivers drains already queued bytes and finalizes the
        // translator even if a broken backend retained a sender after exit.
        event_bus.wait_output_drained(OUTPUT_DRAIN_TIMEOUT).await;
    }
}

/// The single projection persisted by the worker and then read back for SSE.
struct QueuedCommandResult {
    exit_code: i32,
    status: CommandStatus,
    result_json: String,
}

/// Foreground lease hosts use the same result projection as pushed and
/// daemon-pulled commands. Post-command lease publication happens afterwards.
pub fn foreground_result(
    result: &Result<CommandOutcome, crate::command::error::CommandError>,
    contributions: ResultContributions,
) -> CommandResult {
    let projected =
        QueuedCommandResult::build(result, &Ok(PushBackOutcome::NotConfigured), contributions);
    serde_json::from_str(&projected.result_json).expect("typed command result")
}

pub(crate) fn finish_result_fields(
    value: &mut CommandResult,
    outcome: &Result<CommandOutcome, crate::command::error::CommandError>,
    path: &[&str],
    git: Option<crate::data::fs::api_db::GitResult>,
    output_dir: &std::path::Path,
) {
    value.git = git;
    value.outputs = Some(crate::data::fs::command_outputs::summarize_output_dir(
        output_dir,
    ));
    if crate::command::dispatch::catalogue::CommandCatalogue::get()
        .canonical_path(path)
        .join(" ")
        != "exec prompt"
    {
        value.final_message = None;
    }
    if value.data.is_none() {
        if let Ok(outcome) = outcome {
            value.data = catalogue_json(outcome);
        }
    }
}

fn failure(
    stage: &str,
    code: &str,
    message: impl Into<String>,
    step: Option<String>,
) -> CommandFailure {
    CommandFailure {
        stage: stage.into(),
        code: code.into(),
        message: message.into(),
        step,
        details: None,
    }
}

/// Add what became of the push. A failed one fails the command, whatever its
/// execution did.
fn apply_push(result: &mut CommandResult, push: &Result<PushBackOutcome, PushBackError>) {
    match push {
        Ok(PushBackOutcome::NotConfigured) => {}
        Ok(PushBackOutcome::NothingToPush) => result.pushed = Some(None),
        Ok(PushBackOutcome::Pushed(pushed)) => result.pushed = Some(Some(pushed.clone())),
        Err(error) => {
            result.outcome = Some(CommandStatusKind::Error);
            result.exit_code = Some(1);
            result.error = Some(error.message.clone());
            result.error_status = Some(500);
            result.stage = Some(error.stage.into());
            result.failure = Some(failure(
                error.stage,
                error.code(),
                error.message.clone(),
                None,
            ));
            result.pushed = Some(None);
        }
    }
}

/// Whether awman pushes after a success of this subcommand.
fn is_published(subcommand: &str) -> bool {
    let path: Vec<&str> = subcommand.split_whitespace().collect();
    matches!(
        crate::command::dispatch::catalogue::CommandCatalogue::get()
            .canonical_path(&path)
            .as_slice(),
        ["exec", "prompt" | "workflow"]
    )
}

/// Whether awman pushes the work of the session's commands.
pub(crate) fn session_pushes(
    store: &SqliteSessionStore,
    session_id: &str,
) -> Result<bool, crate::data::error::DataError> {
    Ok(store
        .get_session(session_id)?
        .is_some_and(|session| session.pushes()))
}

/// Preserve the legacy explicit setup_error:null through the foundation
/// type's Option<Value> deserialization (which otherwise treats null as absent).
fn read_command_result(json: &str) -> Option<CommandResult> {
    let mut result: CommandResult = serde_json::from_str(json).ok()?;
    if result.setup_error.is_none() {
        result.setup_error = serde_json::from_str::<serde_json::Value>(json)
            .ok()?
            .get("setup_error")
            .cloned();
    }
    Some(result)
}

impl QueuedCommandResult {
    fn new(
        result: &Result<CommandOutcome, crate::command::error::CommandError>,
        push: &Result<PushBackOutcome, PushBackError>,
    ) -> Self {
        Self::build(result, push, Default::default())
    }

    fn build(
        result: &Result<CommandOutcome, crate::command::error::CommandError>,
        push: &Result<PushBackOutcome, PushBackError>,
        contributions: ResultContributions,
    ) -> Self {
        use crate::command::error::CommandError;
        let exit_code = result.as_ref().map_or_else(
            |error| i32::from(error.exit_code()),
            CommandOutcome::exit_code,
        );
        let mut outcome = match result {
            Err(CommandError::Aborted) => CommandStatusKind::Aborted,
            Err(_) => CommandStatusKind::Error,
            Ok(CommandOutcome::ExecWorkflow(o)) if o.exit_code.is_none() => {
                CommandStatusKind::Paused
            }
            Ok(_) => contributions.workflow_outcome.unwrap_or(if exit_code == 0 {
                CommandStatusKind::Done
            } else {
                CommandStatusKind::Error
            }),
        };
        if outcome == CommandStatusKind::Done && exit_code != 0 {
            outcome = CommandStatusKind::Error;
        }
        let mut json = CommandResult {
            automation: match result {
                Ok(outcome) => outcome.automation().cloned(),
                Err(CommandError::AutomationFailed { automation, .. }) => {
                    automation.as_deref().cloned()
                }
                // A cancelled (or otherwise failed) automation command keeps
                // its frozen execution assurance.
                Err(_) => contributions.automation_result.clone(),
            },
            exit_code: Some(exit_code),
            outcome: Some(outcome),
            error: result.as_ref().err().map(ToString::to_string),
            error_status: result.as_ref().err().map(|error| error.http_status()),
            // Legacy `stage`, filled exactly as before WI 0137: only for an
            // unresolved prerequisite (WI 0149) and, below, a push failure.
            // `failure.stage` is set for every failure.
            stage: match result {
                Err(error @ CommandError::WorkflowPrerequisitesUnresolved { .. }) => {
                    Some(error.stage().to_string())
                }
                _ => None,
            },
            failure: result.as_ref().err().map(|error| CommandFailure {
                details: error.details(),
                ..failure(error.stage(), error.code(), error.to_string(), None)
            }),
            worktree_path: match result {
                Err(CommandError::WorktreeExists { path, .. }) if path.is_dir() => {
                    Some(path.display().to_string())
                }
                _ => None,
            },
            pull_request: contributions.pull_request,
            // Automation never promotes an ordinary candidate, whatever the
            // outcome shape (success, failure or cancellation): the answer is
            // the last accepted turn's native-confirmed one, or none. Only a
            // command that ran no automation keeps the translator fallback.
            final_message: match result {
                Ok(outcome) if outcome.automation().is_some() || contributions.automation => {
                    outcome.automation_final_message().map(str::to_owned)
                }
                Err(CommandError::AutomationFailed { final_message, .. }) => final_message.clone(),
                Err(_) if contributions.automation => contributions.automation_final_message,
                _ => contributions.final_message,
            },
            data: contributions.data,
            ..CommandResult::default()
        };
        let failed = &contributions.failed_steps;
        if exit_code != 0 {
            if let Ok(CommandOutcome::ExecWorkflow(workflow)) = result {
                if let Some(report) = &workflow.prerequisites {
                    let error = CommandError::WorkflowPrerequisitesUnresolved {
                        report: Box::new(report.clone()),
                    };
                    json.failure = Some(failure(
                        error.stage(),
                        error.code(),
                        error.to_string(),
                        None,
                    ));
                    json.error = Some(error.to_string());
                }
            }
        }
        // Setup aborts return an Engine error; the phase's own failure is the
        // useful stage and step, while the legacy error still describes it.
        if result.is_err()
            && !contributions.workflow_main_started
            && json.failure.as_ref().is_some_and(|f| f.stage == "step")
        {
            if let Some(step) = failed
                .iter()
                .rev()
                .find(|s| s.phase == FailedStepPhase::Setup)
            {
                json.failure = Some(failure(
                    "setup",
                    failure_codes::SETUP_FAILED,
                    json.error.clone().unwrap_or_else(|| "Setup failed".into()),
                    Some(step.name.clone()),
                ));
            }
        }
        if !contributions.container_started {
            if let Some(reason) = json
                .failure
                .as_mut()
                .filter(|f| f.stage == "step" && f.code != failure_codes::ABORTED)
            {
                reason.stage = "preflight".into();
            }
        }
        if outcome != CommandStatusKind::Done && json.failure.is_none() {
            let reason = contributions
                .workflow_failure
                .unwrap_or_else(|| match outcome {
                    CommandStatusKind::Paused => {
                        failure("step", failure_codes::PAUSED, "Workflow paused", None)
                    }
                    CommandStatusKind::Aborted => {
                        failure("step", failure_codes::ABORTED, "Workflow aborted", None)
                    }
                    CommandStatusKind::Cancelled => {
                        failure("step", failure_codes::CANCELLED, "cancelled", None)
                    }
                    _ => {
                        let step =
                            if contributions.workflow_outcome == Some(CommandStatusKind::Done) {
                                failed
                                    .iter()
                                    .rev()
                                    .find(|s| s.phase == FailedStepPhase::Teardown)
                            } else {
                                failed
                                    .iter()
                                    .rev()
                                    .find(|s| s.phase == FailedStepPhase::Main)
                                    .or_else(|| failed.last())
                            };
                        match step {
                            Some(step) => {
                                let (stage, code) = match step.phase {
                                    FailedStepPhase::Setup => {
                                        ("setup", failure_codes::SETUP_FAILED)
                                    }
                                    FailedStepPhase::Main => ("step", failure_codes::STEP_FAILED),
                                    FailedStepPhase::Teardown => {
                                        ("teardown", failure_codes::TEARDOWN_FAILED)
                                    }
                                };
                                failure(
                                    stage,
                                    code,
                                    format!("Step '{}' failed", step.name),
                                    Some(step.name.clone()),
                                )
                            }
                            None => failure(
                                "step",
                                if matches!(
                                    result,
                                    Ok(CommandOutcome::ExecPrompt(_)
                                        | CommandOutcome::ExecWorkflow(_))
                                ) {
                                    failure_codes::STEP_FAILED
                                } else {
                                    failure_codes::COMMAND_FAILED
                                },
                                format!("Command exited with code {exit_code}"),
                                None,
                            ),
                        }
                    }
                });
            json.error = Some(reason.message.clone());
            json.failure = Some(reason);
        }
        if !failed.is_empty() {
            json.failed_steps = Some(contributions.failed_steps);
        }
        apply_push(&mut json, push);
        Self::from_result(json)
    }

    /// With an explicit `pushed: null` if the session pushes and nothing is
    /// said about it.
    fn with_pushed(self, store: &SqliteSessionStore, session_id: &str) -> Self {
        match session_pushes(store, session_id) {
            Ok(true) => self.map_result(|result| {
                result.pushed.get_or_insert(None);
            }),
            Ok(false) => self,
            Err(error) => {
                tracing::warn!(%error, session_id, "Failed to read whether a session pushes");
                self
            }
        }
    }

    /// The result, if the push that this command owed is decided in it.
    fn with_known_push(&self) -> Option<CommandResult> {
        let result = read_command_result(&self.result_json)?;
        let failed = result.stage.as_deref().is_some_and(|stage| {
            use crate::data::fs::api_db::failure_stages::{GIT_AUTH, PUSH};
            [PUSH, GIT_AUTH].contains(&stage)
        });
        let known = self.status == CommandStatus::Done
            || failed
            || result.pushed.as_ref().is_some_and(Option::is_some);
        known.then_some(result)
    }

    fn from_result(result: CommandResult) -> Self {
        let status = match result.outcome.unwrap_or(CommandStatusKind::Error) {
            CommandStatusKind::Done => CommandStatus::Done,
            CommandStatusKind::Cancelled => CommandStatus::Cancelled,
            _ => CommandStatus::Error,
        };
        Self {
            exit_code: result.exit_code.unwrap_or(0),
            status,
            result_json: serde_json::to_string(&result).expect("command result is serializable"),
        }
    }

    fn map_result(self, update: impl FnOnce(&mut CommandResult)) -> Self {
        let mut result = read_command_result(&self.result_json).expect("serialized command result");
        update(&mut result);
        Self::from_result(result)
    }

    fn with_worktree(self, path: Option<std::path::PathBuf>) -> Self {
        self.map_result(|result| {
            result.worktree_path = path
                .map(|p| p.display().to_string())
                .or(result.worktree_path.take());
        })
    }

    fn cancelled(self, request: &CancelRequest) -> Self {
        self.map_result(|result| {
            let stage = result
                .failure
                .as_ref()
                .map(|f| f.stage.clone())
                .unwrap_or_else(|| "step".into());
            result.outcome = Some(CommandStatusKind::Cancelled);
            result.failure = Some(request.reason.failure(&stage));
            // The one session rule: an agent's own nonzero exit is kept, a
            // clean or missing one becomes the cancelled exit code.
            result.exit_code = Some(crate::engine::agent_runtime::session::session_exit_code_of(
                result.exit_code.filter(|code| *code != 0),
                true,
            ));
            result.error = Some(request.reason.message().into());
            result.cancelled_at = Some(request.requested_at.clone());
            // Preserve WI 0135's legacy cancellation fields.
            result.error_status = None;
            result.stage = None;
        })
    }

    fn persist(
        &self,
        store: &SqliteSessionStore,
        command_id: &str,
    ) -> Result<(), crate::data::error::DataError> {
        store.complete_command(
            command_id,
            self.status,
            Some(self.exit_code),
            Some(&self.result_json),
        )
    }

    fn sidecar(&self, attempt: u32) -> CommandCompletion {
        CommandCompletion {
            attempt,
            status: self.status,
            exit_code: self.exit_code,
            result_json: self.result_json.clone(),
            finished_at: awman_time::Utc::now().to_rfc3339(),
        }
    }

    /// Write the row with a bounded retry. On failure the last error is
    /// returned and the sidecar remains for the next startup.
    async fn persist_with_retry(
        &self,
        store: &SqliteSessionStore,
        command: &CommandRecord,
    ) -> Result<(), crate::data::error::DataError> {
        let mut attempts_left = COMPLETION_WRITE_ATTEMPTS;
        loop {
            attempts_left -= 1;
            match self.persist(store, &command.id) {
                Ok(()) => return Ok(()),
                Err(error) if attempts_left == 0 => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, session_id = %command.session_id, command_id = %command.id, "Retrying command completion write");
                    tokio::time::sleep(COMPLETION_WRITE_RETRY_DELAY).await;
                }
            }
        }
    }

    async fn publish(
        &self,
        store: &SqliteSessionStore,
        paths: &ApiPaths,
        command: &CommandRecord,
        sender: &super::event_bus::EventBusSender,
    ) {
        let this = Self {
            exit_code: self.exit_code,
            status: self.status,
            result_json: self.result_json.clone(),
        };
        this.with_pushed(store, &command.session_id)
            .seal_and_publish(store, paths, command, sender)
            .await;
    }

    async fn seal_and_publish(
        &self,
        store: &SqliteSessionStore,
        paths: &ApiPaths,
        command: &CommandRecord,
        sender: &super::event_bus::EventBusSender,
    ) {
        // The one point that decides between this result and the end of the
        // command's lease: whichever is recorded first stands.
        let id = CommandId::parse(&command.id).expect("persisted command id");
        let mut sealed = store.seal_completion(&id);
        for _ in 1..COMPLETION_WRITE_ATTEMPTS {
            if sealed.is_ok() {
                break;
            }
            tokio::time::sleep(COMPLETION_WRITE_RETRY_DELAY).await;
            sealed = store.seal_completion(&id);
        }
        match sealed {
            Ok(None) => {}
            Ok(Some(ended)) if self.status != CommandStatus::Cancelled => {
                let ended = CancelRequest {
                    requested_at: awman_time::Utc::now().to_rfc3339(),
                    reason: ended,
                };
                let this = Self {
                    exit_code: self.exit_code,
                    status: self.status,
                    result_json: self.result_json.clone(),
                };
                return Box::pin(
                    this.cancelled(&ended)
                        .publish(store, paths, command, sender),
                )
                .await;
            }
            Ok(Some(_)) => {}
            // The end of a lease can't be written now either. The sidecar
            // still keeps the result, so that no restart runs this again.
            Err(error) => {
                tracing::error!(%error, command_id = %command.id, "Failed to fix a command's completion");
            }
        }
        if sender.redaction().is_empty() {
            self.publish_redacted(store, paths, command, sender).await;
            return;
        }
        let mut result: CommandResult =
            serde_json::from_str(&self.result_json).expect("typed command result");
        sender.redaction().redact_result(&mut result);
        let redacted = Self {
            exit_code: self.exit_code,
            status: self.status,
            result_json: serde_json::to_string(&result).expect("typed command result"),
        };
        redacted
            .publish_redacted(store, paths, command, sender)
            .await;
    }

    async fn publish_redacted(
        &self,
        store: &SqliteSessionStore,
        paths: &ApiPaths,
        command: &CommandRecord,
        sender: &super::event_bus::EventBusSender,
    ) {
        // Never write a competing sidecar for an unfinished automation commit
        // or its pending log batch. Recovery derives that command from SQLite.
        let ready = store.with_conn(|c| {
            crate::data::automation_store::validate_command_result(c, &command.id, Some(&self.result_json))?;
            let pending: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM agent_executions WHERE command_id=? AND (launch_phase!='ended' OR pending_events_json IS NOT NULL))", [&command.id], |r| r.get(0))?;
            if pending { return Err(crate::data::error::DataError::Other("automation completion awaits recovery".into())); }
            Ok(())
        });
        if let Err(error) = ready {
            tracing::error!(%error, command_id = %command.id, "Command completion refused; recovery required");
            sender.lifecycle_publisher().abort(&error.to_string());
            if let Ok(id) = crate::data::ids::CommandId::parse(&command.id) {
                crate::command::automation::controller::global().release_leases(&id);
                let automation = crate::data::automation_store::AutomationStore::from_store(store);
                let recovered = (|| -> Result<(), crate::data::error::DataError> {
                    if let Some(execution) = automation.current_execution(&id)? {
                        automation.fail_uncommitted_storage(
                            &execution.execution_id,
                            &error.to_string(),
                        )?;
                    }
                    // Other commands may still run here, so only this one.
                    let scope = RecoveryScope {
                        only: Some(&id),
                        damaged: &[],
                        known_push: self.with_known_push(),
                    };
                    recover_automation_executions(store, paths, &scope)?;
                    Ok(())
                })();
                match recovered {
                    Ok(()) if store.is_push_deferred(&id).unwrap_or(false) => {
                        sender.hand_over();
                        tracing::warn!(command_id = %command.id, "The command's push is finished by its recovery");
                    }
                    Ok(())
                        if store
                            .get_command(&command.id)
                            .ok()
                            .flatten()
                            .is_some_and(|c| c.status.is_terminal()) =>
                    {
                        sender.recovered_terminal(
                            paths.read_command_events(&command.session_id, &command.id),
                        );
                    }
                    Ok(()) => {
                        sender.require_recovery();
                        tracing::error!(command_id = %command.id, "automation recovery remains pending")
                    }
                    Err(error) => {
                        sender.require_recovery();
                        tracing::error!(%error, command_id = %command.id, "automation storage requires recovery")
                    }
                }
            }
            return;
        }
        // Durable before the row: from here on a restart finalizes this
        // attempt rather than running its side effects again.
        if let Err(error) = paths.write_command_completion(
            &command.session_id,
            &command.id,
            &self.sidecar(command.attempt),
        ) {
            tracing::error!(%error, session_id = %command.session_id, command_id = %command.id, "Failed to write completion sidecar");
            sender.lifecycle_publisher().abort(&error.to_string());
            if let Ok(id) = crate::data::ids::CommandId::parse(&command.id) {
                crate::command::automation::controller::global().release_leases(&id);
            }
            sender.require_recovery();
            return;
        }
        let persisted = self.persist_with_retry(store, command).await;
        if let Err(error) = &persisted {
            tracing::error!(%error, session_id = %command.session_id, command_id = %command.id, attempt = command.attempt, "Failed to store command completion; startup recovery will finalize the row from its sidecar");
        }
        if let Err(error) = persisted {
            sender.lifecycle_publisher().abort(&error.to_string());
            if let Ok(id) = crate::data::ids::CommandId::parse(&command.id) {
                crate::command::automation::controller::global().release_leases(&id);
            }
            sender.require_recovery();
            return;
        }
        let row = match store.get_command(&command.id) {
            Ok(Some(row)) => row,
            _ => {
                sender
                    .lifecycle_publisher()
                    .abort("cannot read committed command");
                if let Ok(id) = crate::data::ids::CommandId::parse(&command.id) {
                    crate::command::automation::controller::global().release_leases(&id);
                }
                sender.require_recovery();
                return;
            }
        };
        if let Err(error) = sender.try_finish(terminal_payload(&row)) {
            tracing::error!(%error, "command recorded, terminal publication pending recovery");
            if let Ok(id) = crate::data::ids::CommandId::parse(&command.id) {
                crate::command::automation::controller::global().release_leases(&id);
            }
            sender.require_recovery();
            return;
        }
        // Terminal clients receive their close result and logical exit only
        // after the command result and its terminal log flush are acknowledged.
        if let (Ok(id), Some(result)) = (
            crate::data::ids::CommandId::parse(&command.id),
            row.result.as_deref().and_then(read_command_result),
        ) {
            crate::command::automation::controller::global().command_finalized(&id, &result);
        }
        if let Err(error) = paths.remove_command_completion(&command.session_id, &command.id) {
            tracing::warn!(%error, session_id = %command.session_id, command_id = %command.id, "Failed to remove completion sidecar");
        }
    }
}

/// WI 0070 crash recovery, before generic stale recovery: automation
/// executions whose owner died are finalized `execution_lost`
/// (unacknowledged turns `delivery_unknown`), never requeued or replayed.
/// Executions a live owner still holds are left alone. A command whose
/// execution already ended (the owner died before storing the command
/// result) is finalized from that durable execution: its frozen assurance,
/// its recorded primary failure (cancellation included) and the last turn's
/// confirmed answer. Returns the finalized command IDs.
///
/// A success of a session that pushes is not finalized here: whether its work
/// was pushed is not known. The command stays `running`, and
/// [`QueueWorker::finish_recovered_push`] ends it.
pub(crate) fn recover_automation_executions(
    store: &SqliteSessionStore,
    paths: &ApiPaths,
    scope: &RecoveryScope<'_>,
) -> Result<Vec<String>, crate::data::error::DataError> {
    let automation = crate::data::automation_store::AutomationStore::from_store(store);
    for execution in automation.list_recoverable()? {
        if execution.pending_events.is_none()
            || scope.only.is_some_and(|id| id != &execution.command_id)
            || automation.lease_held(&execution.execution_id)?
        {
            continue;
        }
        let _authority = automation.acquire_lease(&execution.execution_id)?;
        let Some(command) = store.get_command(execution.command_id.as_str())? else {
            tracing::error!(command_id = %execution.command_id, execution = %execution.execution_id, "An execution names a command that is not stored; it is skipped");
            continue;
        };
        unless_database(
            CommandLogWriter::recover_lifecycle(paths, &command, &automation),
            &execution.command_id,
        )?;
    }
    use crate::command::automation::ExecutionController;
    let commands = match scope.only {
        Some(id) => ExecutionController::recover_command(&automation, id),
        None => ExecutionController::recover(&automation),
    }
    .map_err(crate::data::error::DataError::Other)?;
    let mut finalized = Vec::new();
    for id in commands {
        let recovered = finalize_automation_command(store, paths, &automation, &id, scope);
        match unless_database(recovered, &id)? {
            Some(Finalized::Now) => finalized.push(id.as_str().to_owned()),
            Some(Finalized::WriteLost) => {
                return Err(crate::data::error::DataError::Other(
                    "recovered automation command finalization lost its compare-and-swap".into(),
                ))
            }
            Some(Finalized::NotDue | Finalized::Deferred) | None => {}
        }
    }
    Ok(finalized)
}

/// What [`recover_automation_executions`] looks at, and what is known of it.
#[derive(Default)]
pub(crate) struct RecoveryScope<'a> {
    /// `None`: every command without an owner.
    pub only: Option<&'a CommandId>,
    /// Commands whose recorded completion was of no use.
    pub damaged: &'a [CommandId],
    /// The result of a command whose push is decided already.
    pub known_push: Option<CommandResult>,
}

/// `None` for a failure that concerns only this command: it is logged, and the
/// others are still recovered. An unusable database stops everything.
pub(crate) fn unless_database<T>(
    result: Result<T, crate::data::error::DataError>,
    command: &CommandId,
) -> Result<Option<T>, crate::data::error::DataError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error @ crate::data::error::DataError::Sqlite(_)) => Err(error),
        Err(error) => {
            tracing::error!(command_id = %command, %error, "A command could not be recovered from its records");
            Ok(None)
        }
    }
}

/// What became of a command whose execution has ended.
enum Finalized {
    Now,
    /// It is not stored any more, or has its end already.
    NotDue,
    /// The database did not take the write, though nobody else owns the row.
    WriteLost,
    /// It stays `running` until its push is resolved.
    Deferred,
}

/// The end of a command, derived from the records of its execution.
struct RecoveredEnd {
    command: CommandRecord,
    session: Option<SessionRecord>,
    status: CommandStatus,
    result: CommandResult,
    /// It succeeded, and its session pushes the work of such a command.
    owes_push: bool,
}

impl RecoveredEnd {
    fn apply_push(&mut self, push: &Result<PushBackOutcome, PushBackError>) {
        apply_push(&mut self.result, push);
        if push.is_err() {
            self.status = CommandStatus::Error;
        }
        self.owes_push = false;
    }

    fn completion(&self) -> CommandCompletion {
        CommandCompletion {
            attempt: self.command.attempt,
            status: self.status,
            exit_code: self.result.exit_code.unwrap_or(0),
            result_json: serde_json::to_string(&self.result).expect("typed command result"),
            finished_at: awman_time::Utc::now().to_rfc3339(),
        }
    }
}

fn finalize_automation_command(
    store: &SqliteSessionStore,
    paths: &ApiPaths,
    automation: &crate::data::automation_store::AutomationStore,
    id: &CommandId,
    scope: &RecoveryScope<'_>,
) -> Result<Finalized, crate::data::error::DataError> {
    if store.is_push_deferred(id)? {
        return Ok(Finalized::Deferred);
    }
    let damaged = scope.damaged.contains(id);
    let Some(mut end) = recovered_end(store, paths, automation, id, damaged, None)? else {
        return Ok(Finalized::NotDue);
    };
    if let Some(known) = &scope.known_push {
        if end.owes_push && known.stage.is_some() {
            end.status = CommandStatus::Error;
            end.result.outcome = Some(CommandStatusKind::Error);
            end.result.exit_code = Some(1);
            end.result.error = known.error.clone();
            end.result.error_status = known.error_status;
            end.result.stage = known.stage.clone();
            end.result.failure = known.failure.clone();
        }
        if known.pushed.is_some() {
            end.result.pushed = known.pushed.clone();
        }
        end.owes_push = false;
    }
    let completion = end.completion();
    if end.owes_push {
        // Nothing is pushed for a result that could not be recorded.
        store.with_conn(|conn| {
            crate::data::automation_store::validate_command_result(
                conn,
                id.as_str(),
                Some(&completion.result_json),
            )
        })?;
        return Ok(if store.defer_push(id, end.command.attempt)? {
            Finalized::Deferred
        } else {
            Finalized::WriteLost
        });
    }
    if store.finalize_running_command(id.as_str(), &completion)? {
        finalize_unowned_command(store, paths, id.as_str())?;
        Ok(Finalized::Now)
    } else {
        Ok(Finalized::WriteLost)
    }
}

/// How a `running` command whose execution has ended ends, `None` if it does
/// not run any more. `damaged`: its recorded completion was of no use.
/// `stopped` cancels it for a reason that is not recorded with it.
fn recovered_end(
    store: &SqliteSessionStore,
    paths: &ApiPaths,
    automation: &crate::data::automation_store::AutomationStore,
    id: &CommandId,
    damaged: bool,
    stopped: Option<CancelRequest>,
) -> Result<Option<RecoveredEnd>, crate::data::error::DataError> {
    let Some(command) = store.get_command(id.as_str())? else {
        tracing::error!(command_id = %id, "An execution names a command that is not stored; it is skipped");
        return Ok(None);
    };
    if command.status != CommandStatus::Running {
        return Ok(None);
    }
    let session = store.get_session(&command.session_id)?;
    let pushes = session.as_ref().is_some_and(SessionRecord::pushes);
    if let Some(execution) = automation.current_execution(id)? {
        if automation.profile_cleanup_pending(&execution.execution_id)? {
            automation.finish_profile_cleanup(&execution.execution_id, false)?;
        }
    }
    let execution = automation.current_execution(id)?;
    let assurance = Some(
        execution
            .as_ref()
            .and_then(|e| e.final_assurance.clone())
            .ok_or_else(|| {
                crate::data::error::DataError::Other(
                    "missing frozen assurance for recovered execution".into(),
                )
            })?,
    );
    let end_failure = execution.as_ref().and_then(|e| e.end_failure.clone());
    let lost_message = "awman stopped while this execution was running; it was finalized without replay (use an explicit native resume to continue)";
    let request = store
        .with_conn(|conn| CancelRequest::read(conn, id))?
        .or(stopped);
    let cancelled = end_failure
        .as_ref()
        .is_some_and(|f| f.code == crate::command::automation::admission::codes::CANCELLED)
        || request.is_some();
    // The last turn's confirmed answer, from the durable rows only.
    let final_message = match &execution {
        Some(e) if command.subcommand == "exec prompt" => {
            let mut cursor = None;
            let mut turns = Vec::new();
            loop {
                let page = automation.list_turns(id, cursor.as_deref(), Some(200))?;
                turns.extend(page.items);
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            turns.retain(|t| t.execution_id == e.execution_id);
            crate::command::automation::results::final_message(&turns)
        }
        _ => None,
    };
    // The provider's exit died with the process: the one automation
    // exit rule decides from the cancellation and the failure.
    let mut exit_code = crate::command::automation::launch::automation_exit_code(
        crate::command::automation::launch::ProviderExit::Unknown,
        cancelled,
        end_failure.is_some(),
    );
    // Only a run that ended well is pushed, so an exit code that was seen
    // after all counts here.
    let failed_exit = command
        .result
        .as_deref()
        .and_then(read_command_result)
        .and_then(|interim| interim.exit_code)
        .filter(|code| pushes && *code != 0);
    let published = pushes && is_published(&command.subcommand);
    // An execution says nothing about the other steps of a workflow.
    let unknown = published && (damaged || command.subcommand != "exec prompt");
    let step_failure = |code: &str, message: String| {
        failure(
            crate::data::fs::api_db::failure_stages::STEP,
            code,
            message,
            None,
        )
    };
    let (status, kind, failure_record) = match &end_failure {
        _ if cancelled => (
            CommandStatus::Cancelled,
            CommandStatusKind::Aborted,
            request
                .filter(|request| request.reason.is_lease_end())
                .map(|request| {
                    request
                        .reason
                        .failure(crate::data::fs::api_db::failure_stages::STEP)
                }),
        ),
        None if failed_exit.is_some() || unknown => {
            let failure = match failed_exit {
                Some(code) => step_failure(
                    failure_codes::STEP_FAILED,
                    format!("Command exited with code {code}"),
                ),
                None => step_failure(
                    crate::data::agent_failure::EXECUTION_LOST,
                    "awman stopped while this command ended, and how it ended is not known; it was not started again".into(),
                ),
            };
            exit_code = failed_exit.unwrap_or(1);
            (
                CommandStatus::Error,
                CommandStatusKind::Error,
                Some(failure),
            )
        }
        None => (CommandStatus::Done, CommandStatusKind::Done, None),
        Some(f) => (
            CommandStatus::Error,
            CommandStatusKind::Error,
            Some(failure(
                crate::data::fs::api_db::failure_stages::STEP,
                crate::data::agent_failure::ALL
                    .iter()
                    .copied()
                    .find(|known| *known == f.code)
                    .unwrap_or(f.code.as_str()),
                if f.code == crate::data::agent_failure::EXECUTION_LOST {
                    lost_message
                } else {
                    &f.message
                },
                None,
            )),
        ),
    };
    let result = CommandResult {
        outcome: Some(kind),
        exit_code: Some(exit_code),
        error: failure_record.as_ref().map(|f| f.message.clone()),
        failure: failure_record,
        automation: assurance,
        final_message,
        outputs: Some(crate::data::fs::command_outputs::summarize_output_dir(
            &paths.command_output_dir(&command.session_id, &command.id),
        )),
        pushed: pushes.then_some(None),
        ..CommandResult::default()
    };
    let owes_push = published
        && status == CommandStatus::Done
        && command.worker_id.as_deref() != Some(crate::command::recovery::PULLED);
    Ok(Some(RecoveredEnd {
        command,
        session,
        status,
        result,
        owes_push,
    }))
}

/// Read the terminal event from the same row the status route serves. The row
/// must have been persisted before this function is called.
pub(crate) fn terminal_payload(command: &CommandRecord) -> EventPayload {
    let result: Option<CommandResult> = command.result.as_deref().and_then(read_command_result);
    EventPayload::CommandStatus {
        status: result.as_ref().and_then(|r| r.outcome).unwrap_or(
            command
                .status
                .terminal_wire_kind()
                .unwrap_or(CommandStatusKind::Error),
        ),
        exit_code: result
            .as_ref()
            .and_then(|r| r.exit_code)
            .or(command.exit_code),
        // Exactly the row's `result.error` (WI 0137 §2): the event and the
        // status route are two views of one value. The pre-0137 push-failure
        // event's `push: ` prefix is gone; `result.failure.stage` names it.
        error: result.as_ref().and_then(|r| r.error.clone()),
        result: result.map(Box::new),
    }
}

/// Finish a command which never had a worker (setup failed, queued cancel),
/// or repair its final pair at startup. No active bus exists for such a row.
pub(crate) fn finalize_unowned_command(
    store: &SqliteSessionStore,
    paths: &ApiPaths,
    id: &str,
) -> Result<(), crate::data::error::DataError> {
    let _guard = one_finalization();
    let Some(command) = store.get_command(id)? else {
        return Ok(());
    };
    if !command.status.is_terminal() {
        return Ok(());
    }
    CommandLogWriter::recover_lifecycle(
        paths,
        &command,
        &crate::data::automation_store::AutomationStore::from_store(store),
    )?;
    // Completed history (including pre-0137 rows) is immutable. A restart
    // must not describe today's checkout or change the original finish time.
    if paths
        .read_command_events(&command.session_id, id)
        .iter()
        .any(|event| {
            event.attempt == command.attempt && matches!(event.payload, EventPayload::Done)
        })
    {
        return Ok(());
    }
    let mut result: CommandResult = command
        .result
        .as_deref()
        .and_then(read_command_result)
        .unwrap_or_default();
    if result.outcome.is_some() && result.outputs.is_some() {
        // An already structured terminal row is immutable. Only repair a
        // missing terminal pair after a crash; never recompute checkout facts
        // from a checkout that may have changed since this command ended.
        return CommandLogWriter::append_terminal(
            paths,
            &command,
            store,
            terminal_payload(&command),
        );
    }
    result.exit_code = result.exit_code.or(command.exit_code);
    if result.outcome.is_none() {
        result.outcome = command.status.terminal_wire_kind();
    }
    if result.failure.is_none() && result.outcome != Some(CommandStatusKind::Done) {
        let cancelled = result.outcome == Some(CommandStatusKind::Cancelled);
        let setup = result.setup_error.is_some();
        result.failure = Some(failure(
            if setup { "setup" } else { "preflight" },
            if cancelled {
                failure_codes::CANCELLED
            } else if setup {
                failure_codes::SETUP_FAILED
            } else {
                failure_codes::INTERNAL
            },
            result.error.clone().unwrap_or_else(|| {
                if cancelled {
                    "cancelled".into()
                } else {
                    "Command failed".into()
                }
            }),
            None,
        ));
    }
    if result.outputs.is_none() {
        result.outputs = Some(crate::data::fs::command_outputs::summarize_output_dir(
            &paths.command_output_dir(&command.session_id, id),
        ));
    }
    if result.pushed.is_none() && session_pushes(store, &command.session_id)? {
        result.pushed = Some(None);
    }
    // There is no captured base for an unowned command. Never attribute the
    // user's existing files to a command that did not start.
    let completion = QueuedCommandResult::from_result(result);
    completion.persist(store, id)?;
    if let Some(command) = store.get_command(id)? {
        CommandLogWriter::append_terminal(paths, &command, store, terminal_payload(&command))?;
    }
    Ok(())
}

/// Setup completion and a queued cancellation can race, and so can a start of
/// the worker and the recovery of a push. Only one at a time can inspect and
/// append a command's final pair.
fn one_finalization() -> std::sync::MutexGuard<'static, ()> {
    static FINALIZATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    FINALIZATION
        .lock()
        .expect("terminal finalization lock poisoned")
}

/// Startup: apply terminal sidecars left by the previous daemon. A `running`
/// row finalizes from its sidecar instead of being requeued, and a sidecar whose
/// row is already terminal is removed without changing the row.
///
/// One that cannot be read or applied is set aside, and its command is returned:
/// it may already have finished, so the caller must end it without running it
/// again. Only an error of the database is returned as one.
pub(crate) fn finalize_completed_from_sidecars(
    store: &SqliteSessionStore,
    paths: &ApiPaths,
) -> Result<Vec<CommandId>, crate::data::error::DataError> {
    let commands = store.list_commands_filtered(&crate::data::fs::api_db::CommandListFilter {
        session_id: None,
        status: None,
        labels: &[],
        limit: i64::MAX,
    })?;
    let mut unknown = Vec::new();
    for command in commands {
        let (session_id, id) = (&command.session_id, &command.id);
        match command.status {
            status if status.is_terminal() => {
                if matches!(paths.read_command_completion(session_id, id), Ok(None)) {
                    continue;
                }
                // The previous daemon stopped between the row and the sidecar's
                // removal, possibly before logging the terminal pair (a no-op
                // when the pair is already there).
                let _guard = one_finalization();
                if let Err(error) = CommandLogWriter::append_terminal(
                    paths,
                    &command,
                    store,
                    terminal_payload(&command),
                ) {
                    // The row stands; the next start tries the log again.
                    tracing::error!(%error, session_id, command_id = id, "Failed to append terminal events");
                    continue;
                }
                remove_applied_sidecar(paths, session_id, id);
            }
            // The recovery of its push reads it itself.
            CommandStatus::Running
                if store
                    .is_push_deferred(&CommandId::parse(id).expect("persisted command id"))? => {}
            CommandStatus::Running => match finalize_running_from_sidecar(store, paths, &command) {
                // A second crash can fall between setting a damaged completion
                // aside and recording the loss. Absence then proves nothing.
                Ok(false) if paths.has_command_completion_aside(session_id, id) => {
                    unknown.push(CommandId::parse(id).expect("persisted command id"));
                }
                Ok(_) => {}
                Err(error @ crate::data::error::DataError::Sqlite(_)) => return Err(error),
                Err(error) => {
                    tracing::error!(%error, session_id, command_id = id, "Failed to apply completion sidecar; the command ends as lost");
                    match paths.set_command_completion_aside(session_id, id) {
                        Ok(aside) => {
                            tracing::warn!(session_id, command_id = id, path = %aside.display(), "Kept the completion sidecar aside")
                        }
                        Err(error) => {
                            tracing::warn!(%error, session_id, command_id = id, "Failed to set the completion sidecar aside")
                        }
                    }
                    unknown.push(CommandId::parse(id).expect("persisted command id"));
                }
            },
            _ => {}
        }
    }
    Ok(unknown)
}

/// Finalize a `running` row nobody owns from its sidecar, returning whether the
/// row is terminal now. A sidecar that exists but cannot be read is an error, not
/// absence: it may record a finished command, so the caller must neither requeue
/// nor cancel the row.
pub(super) fn finalize_running_from_sidecar(
    store: &SqliteSessionStore,
    paths: &ApiPaths,
    command: &CommandRecord,
) -> Result<bool, crate::data::error::DataError> {
    let (session_id, id) = (&command.session_id, &command.id);
    let completion = match paths.read_command_completion(session_id, id) {
        Ok(Some(completion)) => completion,
        Ok(None) => return Ok(false),
        Err(error) => {
            return Err(crate::data::error::DataError::Other(format!(
                "command {id}: completion sidecar {} is unreadable, so whether it finished is unknown; restore the file, or remove it to let the command run again: {error}",
                paths.command_completion_path(session_id, id).display()
            )));
        }
    };
    if completion.attempt != command.attempt {
        tracing::warn!(
            session_id,
            command_id = id,
            sidecar_attempt = completion.attempt,
            row_attempt = command.attempt,
            "Removing completion sidecar from another attempt"
        );
        remove_applied_sidecar(paths, session_id, id);
        return Ok(false);
    }
    CommandLogWriter::recover_lifecycle(
        paths,
        command,
        &crate::data::automation_store::AutomationStore::from_store(store),
    )?;
    let completion = with_pushed_field(store, command, completion)?;
    if !store.finalize_running_command(id, &completion)? {
        return Ok(false);
    }
    // Skips the pair if the previous owner already logged the in-memory
    // terminal event carrying these same values.
    match finalize_unowned_command(store, paths, id) {
        Ok(()) => remove_applied_sidecar(paths, session_id, id),
        // The row stands. With the sidecar, the next start tries the log again.
        Err(error) => {
            tracing::error!(%error, session_id, command_id = id, "Failed to append terminal events");
        }
    }
    tracing::info!(session_id, command_id = id, attempt = completion.attempt, status = %completion.status, "Finalized command from completion sidecar");
    Ok(true)
}

/// Say so in a recorded completion that lacks the `pushed` of a session that
/// pushes. A recorded success without it proves no push: that is a failure.
fn with_pushed_field(
    store: &SqliteSessionStore,
    command: &CommandRecord,
    mut completion: CommandCompletion,
) -> Result<CommandCompletion, crate::data::error::DataError> {
    if !session_pushes(store, &command.session_id)? {
        return Ok(completion);
    }
    let mut result = read_command_result(&completion.result_json).ok_or_else(|| {
        crate::data::error::DataError::Other("invalid push session completion result".into())
    })?;
    if result.pushed.is_some() {
        return Ok(completion);
    }
    result.pushed = Some(None);
    if completion.status == CommandStatus::Done && is_published(&command.subcommand) {
        apply_push(
            &mut result,
            &Err(PushBackError::failed(
                "awman stopped before it recorded whether the command's work was pushed",
            )),
        );
        completion.status = CommandStatus::Error;
        completion.exit_code = 1;
    }
    completion.result_json = serde_json::to_string(&result).expect("typed command result");
    Ok(completion)
}

fn remove_applied_sidecar(paths: &ApiPaths, session_id: &str, command_id: &str) {
    if let Err(error) = paths.remove_command_completion(session_id, command_id) {
        tracing::warn!(%error, session_id, command_id, "Failed to remove completion sidecar");
    }
}

/// Factory implemented by the HTTP frontend. Queue lifecycle code only knows
/// the dispatch capability it needs, never the concrete API frontend type.
pub trait ApiCommandFrontendFactory: Send + Sync {
    type Frontend: crate::command::dispatch::DispatchFrontend;
    /// Hosts with an actual dialog response channel may opt in. A PTY alone
    /// does not make unattended workflow control-board defaults interactive.
    fn supports_workflow_dialogs(&self) -> bool {
        false
    }

    /// The worker emits `Done` after post-command stages. The returned frontend
    /// must leave that sentinel to the worker, including when dropped on error.
    ///
    /// `interaction` is the run's resolved interaction (WI 0141): the frontend
    /// sets `AgentIo::initial_size = interaction.pty_size` and reports
    /// `headless` from it, and decides nothing else about it.
    ///
    /// `shared_store` is the daemon's one session store (the worker's own
    /// `Arc`); the frontend hosts automation on it and opens no database.
    fn frontend_for(
        &self,
        cmd: &CommandRecord,
        event_bus: super::event_bus::EventBusSender,
        state_writer: CommandStateWriter,
        interaction: crate::command::interaction::InteractionDecision,
        shared_store: &Arc<SqliteSessionStore>,
    ) -> Self::Frontend;
}

/// The interaction a claimed push command runs with (WI 0141).
///
/// Admission already resolved it (refusing a disallowed override) and
/// recorded it in the stored args; this re-reads that choice and sizes the
/// PTY from `settings.terminal` as configured now, so a live size change
/// applies to new terminals only. It never refuses: a setting changed after
/// admission does not fail an accepted command. A row with no recorded
/// choice (written before WI 0141) takes push's configured default.
pub fn push_run_interaction(
    cmd: &CommandRecord,
    settings: &crate::data::config::daemon::DaemonSettings,
) -> crate::command::interaction::InteractionDecision {
    use crate::command::interaction::{decision_for, requested_from_flags, InteractionSlot};
    let path: Vec<&str> = cmd.subcommand.split_whitespace().collect();
    let requested = cmd
        .decode_args()
        .ok()
        .and_then(|args| {
            crate::command::dispatch::catalogue::CommandCatalogue::get()
                .parse_raw_args(&path, &args)
                .ok()
        })
        .and_then(|parsed| {
            requested_from_flags(
                parsed.flag_bool("interactive"),
                parsed.flag_bool("headless"),
            )
        });
    let interaction =
        requested.unwrap_or_else(|| InteractionSlot::WorkerPush.configured(settings).0);
    decision_for(interaction, settings)
}
#[async_trait::async_trait]
pub(crate) trait LeasePostProcess: Send + Sync {
    async fn process(&self, result: CommandResult) -> CommandResult;
}
pub struct QueueWorker<F: ApiCommandFrontendFactory> {
    /// The daemon's one worker share (WI 0143): pushed commands acquire
    /// `JobClass::Push` slots, alternating with pulled leases.
    share: Option<Arc<crate::engine::worker::executor_share::WorkerExecutorShare>>,
    /// Job origins and `outputs_mounted` beside the command rows.
    jobs: Option<crate::data::worker::job_store::JobStore>,
    lease_event_bus: Option<Arc<EventBus>>,
    lease_post_process: Option<Arc<dyn LeasePostProcess>>,
    worker_id: String,
    store: Arc<SqliteSessionStore>,
    engines: Engines,
    sessions: Arc<SessionManager>,
    event_buses: Arc<tokio::sync::Mutex<HashMap<String, Arc<EventBus>>>>,
    paths: ApiPaths,
    frontend_factory: Arc<F>,
    lifecycle: ApiSessionLifecycle,
    lifecycle_store: CommandLifecycleStore,
    cancels: Arc<TokenRegistry>,
    /// The daemon settings as they are now (live reloads included), read when
    /// a command starts so its PTY size is the one configured at spawn.
    /// `None` reads `engines.global_config`.
    daemon_settings: Option<DaemonSettingsSource>,
    snapshots: Option<Arc<SessionSnapshotWork>>,
    leases: Option<Arc<SessionLeases>>,
}

/// Reads the current `daemon` settings.
pub type DaemonSettingsSource =
    Arc<dyn Fn() -> crate::data::config::daemon::DaemonSettings + Send + Sync>;

/// Dependencies collected by API runtime bootstrap before a queue worker is
/// spawned. Keeping this bundle typed avoids a parallel constructor argument
/// list as shared daemon state evolves.
pub struct QueueWorkerDeps<F: ApiCommandFrontendFactory> {
    pub store: Arc<SqliteSessionStore>,
    pub engines: Engines,
    pub sessions: Arc<SessionManager>,
    pub event_buses: Arc<tokio::sync::Mutex<HashMap<String, Arc<EventBus>>>>,
    pub paths: ApiPaths,
    pub frontend_factory: Arc<F>,
    pub lifecycle: ApiSessionLifecycle,
    /// Cancel markers and `/v1/worker/runs` linkage (WI 0135).
    pub lifecycle_store: CommandLifecycleStore,
    /// The daemon's command-cancel tokens; this worker registers each
    /// command it claims.
    pub cancels: Arc<TokenRegistry>,
}

/// Wait until the session is not the command's any more, then let the teardown
/// launch nothing and end the containers that it has, for as long as it goes
/// on. A session without an owner can get one, too: that is recorded with the
/// command.
async fn end_teardown_with_lease(
    requests: CommandLifecycleStore,
    runtime: Arc<dyn crate::engine::agent_runtime::AgentRuntimeEngine>,
    id: CommandId,
    lease: Option<LeaseFence>,
    halt: tokio_util::sync::CancellationToken,
) {
    loop {
        let ended = lease.as_ref().is_some_and(|l| l.fence_reason().is_some())
            || requests
                .cancel_request(&id)
                .is_ok_and(|r| r.is_some_and(|r| r.reason.is_lease_end()));
        if ended {
            halt.cancel();
            let request = StopRequest::kill(LEASE_END_KILL_BUDGET);
            let containers = CommandContainers::of(id.as_str());
            if let Err(error) = containers.stop(runtime.clone(), request).await {
                tracing::warn!(command_id = %id, %error, "Failed to stop a teardown whose lease has ended");
            }
        }
        tokio::time::sleep(LEASE_END_POLL).await;
    }
}

impl<F: ApiCommandFrontendFactory> QueueWorker<F> {
    /// Run the teardown that a cancelled command still owes, if any. The
    /// caller has seen that the command's containers are gone. It runs only
    /// while its session is still the command's: `LeaseLost` if that ended
    /// meanwhile.
    pub(crate) async fn finish_cancelled_teardown(
        &self,
        id: &crate::data::ids::CommandId,
    ) -> Result<(), crate::command::error::CommandError> {
        let Some(cmd) = self.store.get_command(id.as_str())? else {
            return Ok(());
        };
        if cmd.status != CommandStatus::Cancelled {
            return Ok(());
        }
        let Some(cleanup) = self
            .paths
            .read_command_cleanup(&cmd.session_id, id.as_str())?
        else {
            return Ok(());
        };
        // After the end of a lease the workspace is the next owner's.
        let lease = match self.permit(&cmd) {
            Ok(_) if self.lease_end_recorded(id)? => None,
            Ok(lease) => Some(lease),
            Err(CommandError::LeaseLost | CommandError::LeaseRequired) => None,
            Err(error) => return Err(error),
        };
        let Some(lease) = lease else {
            self.paths
                .remove_command_cleanup(&cmd.session_id, id.as_str())?;
            return Ok(());
        };
        let session = self.sessions.get_by_key(&cmd.session_id).ok_or_else(|| {
            crate::command::error::CommandError::Other(format!(
                "Cannot recover cleanup for session {}",
                cmd.session_id
            ))
        })?;
        let session = session.read().await.clone();
        let bus = EventBus::for_attempt(4096, cmd.attempt);
        let writer = CommandStateWriter::new(self.paths.clone(), &cmd.session_id, id.as_str());
        let interaction = self.interaction_for(&cmd);
        let frontend = self.frontend_factory.frontend_for(
            &cmd,
            bus.sender(),
            writer,
            interaction,
            &self.store,
        );
        let mut engines = self.engines.clone();
        let halt = tokio_util::sync::CancellationToken::new();
        engines.runtime = Arc::new(
            super::owned_runtime::CommandOwnedRuntime::new(
                Arc::clone(&engines.runtime),
                id.as_str(),
            )
            .with_lease(lease.clone())
            .with_halt(halt.clone())
            .with_runtime_record(CommandCleanupStore::new(self.store.clone()), id.clone()),
        );
        let _ends_with_lease =
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(end_teardown_with_lease(
                self.lifecycle_store.clone(),
                self.engines.runtime.clone(),
                id.clone(),
                lease,
                halt.clone(),
            )));
        let finished = crate::command::commands::exec_workflow::finish_cancelled_cleanup(
            &engines,
            &session,
            cleanup,
            crate::command::commands::exec_workflow::SharedWorkflowFrontend::new(Box::new(
                frontend,
            )),
        )
        .await;
        if halt.is_cancelled() || self.lease_end_recorded(id)? {
            self.paths
                .remove_command_cleanup(&cmd.session_id, id.as_str())?;
            return Err(CommandError::LeaseLost);
        }
        finished?;
        // Recovery only finishes teardown for an already-cancelled row.
        // Its private bus is intentionally neither published nor logged;
        // restarting sequence zero must not append duplicate event ids.
        self.paths
            .remove_command_cleanup(&cmd.session_id, id.as_str())?;
        Ok(())
    }

    fn lease_end_recorded(&self, id: &CommandId) -> Result<bool, CommandError> {
        let request = self.lifecycle_store.cancel_request(id)?;
        Ok(request.is_some_and(|request| request.reason.is_lease_end()))
    }

    pub fn new(worker_id: String, deps: QueueWorkerDeps<F>) -> Self {
        let jobs = match crate::data::worker::job_store::JobStore::open(deps.store.clone()) {
            Ok(jobs) => Some(jobs),
            Err(error) => {
                tracing::error!(%error, "failed to open the worker job store");
                None
            }
        };
        Self {
            share: None,
            lease_event_bus: None,
            lease_post_process: None,
            jobs,
            worker_id,
            store: deps.store,
            engines: deps.engines,
            sessions: deps.sessions,
            event_buses: deps.event_buses,
            paths: deps.paths,
            frontend_factory: deps.frontend_factory,
            lifecycle: deps.lifecycle,
            lifecycle_store: deps.lifecycle_store,
            cancels: deps.cancels,
            daemon_settings: None,
            snapshots: None,
            leases: None,
        }
    }

    /// Execute a pull-origin row already admitted with a Pull permit. It is
    /// inserted running, so the push pool can never steal it.
    pub(crate) async fn execute_lease(
        &self,
        command: CommandRecord,
        cancel: tokio_util::sync::CancellationToken,
    ) {
        self.execute_command(command, cancel).await;
    }
    pub(crate) fn with_lease_post_process(mut self, post: Arc<dyn LeasePostProcess>) -> Self {
        self.lease_post_process = Some(post);
        self
    }
    pub(crate) fn with_lease_events(mut self, bus: Arc<EventBus>) -> Self {
        self.lease_event_bus = Some(bus);
        self
    }

    /// Without it, a command that names a lease does not run.
    pub fn with_leases(mut self, leases: Arc<SessionLeases>) -> Self {
        self.leases = Some(leases);
        self
    }

    /// The live lease that a claimed command runs under, if its session has
    /// one, or why it must not run.
    fn permit(&self, command: &CommandRecord) -> Result<Option<LeaseFence>, CommandError> {
        let epoch = command.lease_epoch.map(|epoch| epoch as u64);
        match &self.leases {
            Some(leases) => leases.permit(&command.session_id, epoch),
            None if epoch.is_none() => Ok(None),
            None => Err(CommandError::LeaseLost),
        }
    }

    /// Why the command is cancelled now, if it is: a request, or the end of
    /// its lease, whether that is recorded yet or not.
    fn cancelled_by(&self, id: &CommandId, lease: &Option<LeaseFence>) -> Option<CancelRequest> {
        let recorded = self.lifecycle_store.cancel_request(id).ok().flatten();
        let ended = || lease.as_ref()?.fence_reason().map(cancelled_by_lease);
        recorded.or_else(ended)
    }

    pub fn with_snapshots(mut self, work: Arc<SessionSnapshotWork>) -> Self {
        self.snapshots = Some(work);
        self
    }

    /// Read the live `daemon` settings when a command starts (WI 0141).
    pub fn with_daemon_settings(mut self, source: DaemonSettingsSource) -> Self {
        self.daemon_settings = Some(source);
        self
    }

    /// [`push_run_interaction`] against the live settings.
    fn interaction_for(
        &self,
        cmd: &CommandRecord,
    ) -> crate::command::interaction::InteractionDecision {
        let settings = match &self.daemon_settings {
            Some(source) => source(),
            None => crate::data::config::daemon::DaemonSettings::from_merged(
                &self
                    .engines
                    .global_config
                    .daemon
                    .clone()
                    .unwrap_or_default(),
            ),
        };
        push_run_interaction(cmd, &settings)
    }
    pub fn with_executor(
        mut self,
        executor: Arc<crate::engine::daemon::executor::SharedExecutor>,
    ) -> Self {
        self.share = Some(super::push_job::worker_share(&executor));
        self
    }

    /// Record `cmd` as a push-origin job (unless a lease runner already gave
    /// it a pull origin) and its `outputs_mounted` flag. Best effort: a store
    /// failure is logged and never fails the command.
    fn record_job(
        &self,
        cmd: &CommandRecord,
        args: &[String],
        interaction: crate::data::config::daemon::Interaction,
    ) {
        let Some(jobs) = &self.jobs else {
            return;
        };
        let session = self.store.get_session(&cmd.session_id).ok().flatten();
        let spec = super::push_job::push_job_spec(cmd, session.as_ref(), args, interaction);
        if let Err(error) = super::push_job::record_push_job(jobs, cmd, &spec) {
            tracing::warn!(command_id = %cmd.id, %error, "failed to record the push job");
        }
        if let Err(error) = jobs.set_outputs_mounted(&cmd.id, false) {
            tracing::warn!(command_id = %cmd.id, %error, "failed to record outputs_mounted");
        }
    }

    pub async fn run(self) {
        self.run_until(tokio_util::sync::CancellationToken::new())
            .await
    }
    pub async fn run_until(self, stop: tokio_util::sync::CancellationToken) {
        for session in self.sessions.list().await {
            if let Err(error) =
                crate::command::commands::launch_policy::profile_recovery::ProfileRecovery::new(
                    &self.engines,
                )
                .reconcile_repository(&session)
                .await
            {
                tracing::warn!(%error,"profile startup reconciliation remains pending");
            }
        }
        loop {
            if stop.is_cancelled() {
                return;
            }
            let permit = if let Some(share) = &self.share {
                Some(
                    tokio::select! { biased; _=stop.cancelled()=>return, permit=share.acquire(crate::data::worker::JobClass::Push)=>permit },
                )
            } else {
                None
            };
            if stop.is_cancelled() {
                return;
            }
            // Claim and register the cancel token in one step, so a cancel
            // request never finds this command running without an owner.
            let claimed = self.cancels.claim(
                || self.store.claim_next_command(&self.worker_id),
                |cmd| cmd.id.clone(),
            );
            match claimed {
                Ok(Some((cmd, cancel))) => {
                    tracing::info!(
                        worker_id = %self.worker_id,
                        command_id = %cmd.id,
                        session_id = %cmd.session_id,
                        subcommand = %cmd.subcommand,
                        trace_parent = ?cmd.trace_parent,
                        listener = %cmd.listener,
                        "Worker claimed command"
                    );
                    let command_id = cmd.id.clone();
                    Box::pin(self.execute_command(cmd, cancel)).await;
                    self.cancels.unregister(&command_id);
                }
                Ok(None) => {
                    drop(permit);
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Err(e) => {
                    drop(permit);
                    tracing::error!(
                        worker_id = %self.worker_id,
                        error = %e,
                        "Worker failed to claim command"
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn execute_command(
        &self,
        cmd: crate::data::fs::api_db::CommandRecord,
        cancel: tokio_util::sync::CancellationToken,
    ) {
        let command_id = cmd.id.clone();
        let session_id = cmd.session_id.clone();
        let subcommand = cmd.subcommand.clone();

        let secret_id =
            crate::data::ids::CommandId::parse(&command_id).expect("persisted command id");
        // Cancellation wins the claim race even if queued secrets were retired.
        if let Ok(Some(requested)) = self.lifecycle_store.cancel_request(&secret_id) {
            cancel.cancel();
            let completion = QueuedCommandResult::new(
                &Err(crate::command::error::CommandError::Aborted),
                &Ok(PushBackOutcome::NotConfigured),
            )
            .cancelled(&requested);
            self.finish_without_log(&cmd, completion).await;
            return;
        }
        // Asked when the command was sent, and again here: its lease may have
        // ended or changed hands while it waited.
        let lease = match self.permit(&cmd) {
            Ok(lease) => lease,
            Err(error) => {
                cancel.cancel();
                let ended = matches!(error, CommandError::LeaseLost | CommandError::LeaseRequired);
                let mut completion =
                    QueuedCommandResult::new(&Err(error), &Ok(PushBackOutcome::NotConfigured))
                        .map_result(|r| {
                            if let Some(failure) = &mut r.failure {
                                failure.stage = "preflight".into();
                            }
                        });
                if ended {
                    let reason = self
                        .leases
                        .as_ref()
                        .zip(cmd.lease_epoch)
                        .map_or(CancelReason::LeaseLost, |(leases, epoch)| {
                            leases.why_ended(&cmd.session_id, epoch as u64)
                        });
                    completion = completion.cancelled(&CancelRequest {
                        requested_at: awman_time::Utc::now().to_rfc3339(),
                        reason,
                    });
                }
                self.finish_without_log(&cmd, completion).await;
                return;
            }
        };
        // Everything that the command does stops with its lease.
        let _stops_with_lease = lease.as_ref().map(|lease| {
            let (fenced, cancel) = (lease.fenced(), cancel.clone());
            let stop = tokio::spawn(async move {
                fenced.cancelled().await;
                cancel.cancel();
            });
            tokio_util::task::AbortOnDropHandle::new(stop)
        });
        let command_secrets = match self
            .lifecycle_store
            .secret_names(&secret_id)
            .map_err(crate::command::error::CommandError::Data)
            .and_then(|names| {
                self.engines
                    .ephemeral_secrets
                    .for_execution(&secret_id, names.as_deref())
            }) {
            Ok(secrets) => secrets,
            Err(error) => {
                let completion =
                    QueuedCommandResult::new(&Err(error), &Ok(PushBackOutcome::NotConfigured))
                        .map_result(|r| {
                            if let Some(failure) = &mut r.failure {
                                failure.stage = "preflight".into();
                            }
                        });
                self.finish_without_log(&cmd, completion).await;
                return;
            }
        };

        // WI 0145: a command of a `git_auth` session queued before a restart
        // cannot publish with the caller's credential, and must never fall
        // back to the host's: fail before any setup or container.
        let session_record = match self.store.get_session(&session_id) {
            Ok(Some(record)) => Some(record),
            result => {
                let error = match result {
                    Err(e) => crate::command::error::CommandError::Data(e),
                    _ => crate::command::error::CommandError::Other(
                        "session credential policy unavailable".into(),
                    ),
                };
                self.finish_without_log(
                    &cmd,
                    QueuedCommandResult::new(&Err(error), &Ok(PushBackOutcome::NotConfigured)),
                )
                .await;
                return;
            }
        };
        if let Err(error) = crate::command::session_git_transport::check_session_credentials(
            &self.engines,
            &session_id,
            session_record
                .as_ref()
                .and_then(|row| row.git_auth_kind.as_deref()),
        ) {
            let completion =
                QueuedCommandResult::new(&Err(error), &Ok(PushBackOutcome::NotConfigured));
            self.finish_without_log(&cmd, completion).await;
            return;
        }

        // A cancel recorded before this worker owned the command (it lost the
        // race with the claim) still applies.
        let cancel_requested = self
            .lifecycle_store
            .cancel_request(
                &crate::data::ids::CommandId::parse(&command_id)
                    .expect("validated persisted resource id"),
            )
            .ok()
            .flatten();
        if cancel_requested.is_some() {
            cancel.cancel();
        }

        let args = match cmd.decode_args() {
            Ok(args) => args,
            Err(error) => {
                tracing::error!(session_id = %session_id, command_id = %command_id, %error, "Invalid queue record");
                let mut completion = QueuedCommandResult::new(
                    &Err(crate::command::error::CommandError::Other(
                        error.to_string(),
                    )),
                    &Ok(PushBackOutcome::NotConfigured),
                )
                .map_result(|r| {
                    r.outputs = Some(Default::default());
                    if let Some(failure) = &mut r.failure {
                        failure.stage = "preflight".into();
                        failure.code = failure_codes::INVALID_QUEUE_RECORD.into();
                    }
                });
                if let Some(request) = &cancel_requested {
                    completion = completion.cancelled(request);
                }
                self.finish_without_log(&cmd, completion).await;
                return;
            }
        };

        tracing::info!(
            worker_id = %self.worker_id,
            command_id = %command_id,
            session_id = %session_id,
            subcommand = %subcommand,
            args = ?args,
            "Worker executing command"
        );

        // Create command directory (Layer 0).
        if let Err(e) = self.paths.prepare_command_dir(&session_id, &command_id) {
            tracing::error!(
                command_id = %command_id,
                error = %e,
                "Failed to create command directory"
            );
            let completion = QueuedCommandResult::new(
                &Err(crate::command::error::CommandError::Other(format!(
                    "Failed to create command directory: {e}"
                ))),
                &Ok(PushBackOutcome::NotConfigured),
            )
            .map_result(|r| {
                r.outputs = Some(Default::default());
                if let Some(failure) = &mut r.failure {
                    failure.stage = "preflight".into();
                }
            });
            self.finish_without_log(&cmd, completion).await;
            return;
        }

        // Write initial metadata (Layer 0).
        {
            let metadata = serde_json::json!({
                "command_id": command_id,
                "session_id": session_id,
                "subcommand": subcommand,
                "args": args,
                "attempt": cmd.attempt,
                "started_at": cmd.started_at,
                "worker_id": self.worker_id,
                "listener":cmd.listener,
                "trace_parent":cmd.trace_parent,
            });
            self.write_metadata(&session_id, &command_id, &metadata);
        }

        // Create EventBus for this command execution.
        let event_bus = self
            .lease_event_bus
            .clone()
            .unwrap_or_else(|| Arc::new(EventBus::for_attempt(4096, cmd.attempt)));

        if let Some(secrets) = &command_secrets {
            for secret in secrets.values() {
                event_bus.redaction().add(secret.clone());
            }
        }
        self.engines
            .ephemeral_secrets
            .register_session_redaction(&session_id, &event_bus.redaction());

        // The bus owns ordered writes and acknowledges stable log flushes before
        // publishing lifecycle completions. No second writer may append here.
        event_bus.set_log_writer(
            crate::data::fs::api_command_log::OrderedCommandLog::open(
                &self.paths,
                &session_id,
                &command_id,
            )
            .map(|w| Box::new(w) as Box<dyn crate::data::fs::api_command_log::EventLog>),
        );

        // Spawn server-side tracing task — emits structured tracing records
        // for workflow step + phase transitions and the engine-reported
        // CommandStatus. Without this the operator only sees the worker's
        // "Worker executing command" / "Command execution finished" lines and
        // has no signal that an individual step container failed.
        spawn_tracing_subscriber(
            event_bus.subscribe(),
            command_id.clone(),
            session_id.clone(),
            subcommand.clone(),
        );

        // Store EventBus handle for SSE subscribers.
        self.event_buses
            .lock()
            .await
            .insert(command_id.clone(), Arc::clone(&event_bus));

        // A re-queued command says so as the first event of its new attempt,
        // so a client reading the appended log or attached live sees why the
        // output restarts (WI 0136).
        if cmd.attempt > FIRST_ATTEMPT {
            event_bus.sender().emit(EventPayload::StatusMessage {
                phase: "ses_a9d1cbf71942327e98b40cf5ef38a960".into(),
                message: format!("re-queued after restart (attempt {})", cmd.attempt),
            });
        }

        // The API frontend supplies the presentation adapter through its
        // factory; Layer 2 owns everything around command execution.
        let state_writer = CommandStateWriter::new(self.paths.clone(), &session_id, &command_id);
        // A re-queued command continues what its interrupted attempt left:
        // its own worktree and its saved workflow steps.
        let state_writer = if cmd.attempt > FIRST_ATTEMPT {
            state_writer.continuing()
        } else {
            state_writer
        };
        let interaction = self.interaction_for(&cmd);
        let job_interaction = interaction.interaction;
        // A lease prompt body stays private session input: `exec prompt`
        // resolves it from the session as its work item, so it is never added
        // to the arguments (which would deliver it to the agent twice).
        let dispatch_cmd = cmd.clone();
        let frontend = self.frontend_factory.frontend_for(
            &dispatch_cmd,
            event_bus.sender(),
            state_writer.clone(),
            interaction,
            &self.store,
        );

        // Look up the Session.
        let session = match self.sessions.get_by_key(&session_id) {
            Some(s) => s,
            None => {
                tracing::error!(
                    command_id = %command_id,
                    session_id = %session_id,
                    "Session not found in memory"
                );
                drop(frontend);
                wait_for_output_drains(&event_bus, &command_id).await;
                let completion = QueuedCommandResult::new(
                    &Err(crate::command::error::CommandError::Other(
                        "Session not found in memory".into(),
                    )),
                    &Ok(PushBackOutcome::NotConfigured),
                )
                .map_result(|r| {
                    r.outputs = Some(crate::data::fs::command_outputs::summarize_output_dir(
                        &state_writer.output_dir(),
                    ));
                    if let Some(failure) = &mut r.failure {
                        failure.stage = "preflight".into();
                    }
                });
                completion
                    .publish(&self.store, &self.paths, &cmd, &event_bus.sender())
                    .await;
                self.cleanup_event_bus(&command_id).await;
                self.post_execution_check(&session_id, &command_id).await;
                return;
            }
        };

        let context_tracker = crate::command::context::change_tracker::ContextChangeTracker::begin(
            &self.paths,
            &*session.read().await,
            &self.engines.git_engine,
            &session_id,
            &command_id,
            cmd.attempt,
        );
        let mut context_finish = ContextFinishGuard(Some(context_tracker));
        let checkout_root = session.read().await.git_root().to_path_buf();
        let git = Arc::clone(&self.engines.git_engine);
        let root = checkout_root.clone();
        let base_sha = tokio::task::spawn_blocking(move || git.command_base_sha(&root))
            .await
            .ok()
            .flatten();

        // Capture before dispatch: explicit workflow teardown may publish itself.
        // The command's own token bounds the remote head check and push-back
        // (retry backoff included), so a cancel stops them promptly (F1).
        let push_cancel = cancel.clone();
        let baseline = match self.store.get_session(&session_id) {
            Ok(Some(record)) => match self.push_context(&record, &push_cancel) {
                Ok(ctx) => {
                    capture_baseline(
                        (*self.engines.git_engine).clone(),
                        record,
                        ctx,
                        PushEventSink::new(event_bus.sender()),
                    )
                    .await
                }
                Err(error) => Err(error),
            },
            Ok(None) => Ok(None),
            Err(e) => Err(PushBackError::from(crate::engine::error::EngineError::Git(
                e.to_string(),
            ))),
        };
        // A restart after the command's end pushes from this. Without it the
        // command does not start: its work could not be told from what was
        // there before.
        let published =
            is_published(&subcommand) && session_record.as_ref().is_some_and(SessionRecord::pushes);
        if published {
            match self.save_baseline(&secret_id, cmd.attempt, &baseline).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::error!(command_id = %command_id, "The command is not this worker's any more; it does not start");
                    event_bus
                        .sender()
                        .lifecycle_publisher()
                        .abort("the command has another owner");
                    event_bus.sender().require_recovery();
                    self.cleanup_event_bus(&command_id).await;
                    return;
                }
                Err(error) => {
                    tracing::error!(command_id = %command_id, %error, "Failed to record the branch before a command");
                    let completion = QueuedCommandResult::new(
                        &Err(CommandError::Other(
                            "the state of the branch could not be recorded, so the command was not started".into(),
                        )),
                        &Ok(PushBackOutcome::NotConfigured),
                    )
                    .map_result(|r| {
                        if let Some(failure) = &mut r.failure {
                            failure.stage = "preflight".into();
                        }
                    });
                    completion
                        .publish(&self.store, &self.paths, &cmd, &event_bus.sender())
                        .await;
                    self.cleanup_event_bus(&command_id).await;
                    self.post_execution_check(&session_id, &command_id).await;
                    return;
                }
            }
        }

        // WI 0143: the command is a push-origin job of the worker's one job
        // model, and records whether `/awman/output` is actually mounted.
        self.record_job(&cmd, &args, job_interaction);
        // Dispatch through Layer 2.
        let path_parts: Vec<&str> = subcommand.split_whitespace().collect();
        // Every container the command launches is named after it, so a
        // restart can find and stop what a cancelled command left running.
        let mut engines = self.engines.clone();
        // WI 0145: container `push_branch`/`pull_branch` of a `git_auth`
        // session reach the credential through a per-command socket.
        let container_git_socket = match self.container_git_socket(&session_id) {
            Ok(socket) => socket,
            Err(error) => {
                let completion =
                    QueuedCommandResult::new(&Err(error), &Ok(PushBackOutcome::NotConfigured));
                completion
                    .publish(&self.store, &self.paths, &cmd, &event_bus.sender())
                    .await;
                self.cleanup_event_bus(&command_id).await;
                self.post_execution_check(&session_id, &command_id).await;
                return;
            }
        };
        engines.ephemeral_secrets = Arc::new(
            engines
                .ephemeral_secrets
                .with_container_git_socket(container_git_socket.clone()),
        );
        let owned_runtime = Arc::new(
            super::owned_runtime::CommandOwnedRuntime::new(
                Arc::clone(&engines.runtime),
                &command_id,
            )
            .with_runtime_record(
                CommandCleanupStore::new(self.store.clone()),
                secret_id.clone(),
            )
            .with_output_writer(state_writer.clone())
            .with_lease(lease.clone())
            .with_owner(crate::data::terminal::TerminalOwnerInfo {
                owner: crate::data::terminal::TerminalOwner::Command(
                    crate::data::ids::CommandId::parse(&command_id).expect("stored command id"),
                ),
                feature: crate::data::daemon_state::FeatureName::Worker,
                source: None,
                attempt: cmd.attempt,
                allow_remote_input: cmd.allow_remote_input,
            }),
        );
        engines.runtime = owned_runtime.clone();
        // A pushed inline work item (WI 0147) rides on a per-command copy of
        // the session, so it never leaks into the session's next command. A
        // staging directory that cannot be read back is a hard error: the
        // command must not run without the work item it was admitted with.
        let inline_store = super::inline_work_item::InlineWorkItemStore::new(self.paths.clone());
        let session = match inline_store.load(&session_id, &command_id) {
            Ok(None) => session,
            Ok(Some(staged)) => {
                let mut copy = session.read().await.clone();
                copy.set_staged_work_item(staged);
                Arc::new(tokio::sync::RwLock::new(copy))
            }
            Err(error) => {
                let completion = QueuedCommandResult::new(
                    &Err(crate::command::error::CommandError::Other(format!(
                        "the staged inline work item cannot be read: {error}"
                    ))),
                    &Ok(PushBackOutcome::NotConfigured),
                )
                .map_result(|r| {
                    if let Some(failure) = &mut r.failure {
                        failure.stage = "preflight".into();
                    }
                });
                completion
                    .publish(&self.store, &self.paths, &cmd, &event_bus.sender())
                    .await;
                self.cleanup_event_bus(&command_id).await;
                self.post_execution_check(&session_id, &command_id).await;
                return;
            }
        };
        // Bare push-back commit messages follow the repository's source.
        let work_item_source = session
            .read()
            .await
            .effective_config()
            .work_item_source()
            .unwrap_or_default();
        // The command's `/awman/output` directory (WI 0137 §3): the command
        // that mounts it creates (or, for `exec prompt`, clears) it.
        let catalogue = crate::command::dispatch::catalogue::CommandCatalogue::get();
        let profile_access = catalogue.parse_raw_args(&path_parts, &args).is_ok_and(|p| {
            crate::command::commands::launch_policy::settings_profile::requires_local_owner(&p)
        }) || catalogue.lookup(&path_parts).is_some_and(|s| {
            s.api_availability == crate::command::dispatch::catalogue::ApiAvailability::LocalOwner
        });
        if profile_access
            && (cmd.listener != "local"
                || !crate::data::fs::agent_profiles::command_owner(
                    &self.paths,
                    &session_id,
                    &command_id,
                )
                .unwrap_or(false))
        {
            let completion = QueuedCommandResult::new(
                &Err(crate::command::error::CommandError::ProfileOwnerRequired),
                &Ok(PushBackOutcome::NotConfigured),
            );
            completion
                .publish(&self.store, &self.paths, &cmd, &event_bus.sender())
                .await;
            return;
        }
        let settings = self
            .daemon_settings
            .as_ref()
            .map(|source| source())
            .unwrap_or_else(|| {
                crate::data::config::daemon::DaemonSettings::from_merged(
                    &engines.global_config.daemon.clone().unwrap_or_default(),
                )
            });
        let policy = crate::command::session_create::SessionCreatePolicy::new(
            settings
                .worker
                .push_work_dirs
                .iter()
                .map(Into::into)
                .collect(),
            self.paths.session_dir(&session_id),
        )
        .with_workdir_roots(
            settings
                .worker
                .push_work_dir_roots
                .iter()
                .map(Into::into)
                .collect(),
        );
        // Verification can walk host settings. Release the session read lock
        // before the blocking scan, and stop it when this job is cancelled.
        let project = {
            let seed = session.read().await.clone();
            let guard =
                crate::command::launch::host_settings_recovery::CancelFlag::linked(Some(&cancel));
            let cancelled = guard.flag.clone();
            let (target, command) = (engines.clone(), cmd.clone());
            crate::command::launch::off_executor(move || {
                crate::command::project::admission::dequeue(
                    &seed, &target, &policy, &command, &cancelled,
                )
            })
            .await
        };
        let dispatch = match project {
            Ok(Some(admitted)) => {
                crate::command::project::admission::queue::QueuedDispatch::Project(
                    Box::new(crate::command::project::admission::queue::build(
                        admitted,
                        &cmd,
                        engines,
                        cancel,
                        self.paths.command_output_dir(&session_id, &command_id),
                        crate::command::dispatch::CommandFrontend::kind(&frontend),
                    )),
                    frontend,
                )
            }
            Err(error) => crate::command::project::admission::queue::QueuedDispatch::Project(
                Box::new(Err(error)),
                frontend,
            ),
            Ok(None) => {
                crate::command::project::admission::queue::QueuedDispatch::Ordinary(Box::new(
                    Dispatch::new(frontend, session, engines)
                        .with_profile_owner(
                            cmd.listener == "local"
                                && crate::data::fs::agent_profiles::command_owner(
                                    &self.paths,
                                    &session_id,
                                    &command_id,
                                )
                                .unwrap_or(false),
                        )
                        .with_cancellation(cancel)
                        .with_command_secrets(command_secrets)
                        .with_output_dir(self.paths.command_output_dir(&session_id, &command_id)),
                ))
            }
        };
        tracing::info!(
            worker_id = %self.worker_id,
            command_id = %command_id,
            path = ?path_parts,
            "Dispatching command to Layer 2"
        );
        // Catch panics from Layer 2 so a panicking workflow step doesn't
        // silently kill the worker task and leave the command marked
        // `running` forever. Without this, any unwrap()/expect() that
        // fires inside the engine would vanish into tokio's task harness.
        use futures_util::FutureExt as _;
        // Dispatch includes the concrete command futures. Construct and poll
        // them on a job thread with room for those futures, while I/O and
        // spawned tasks continue using the daemon's Tokio runtime. This also
        // keeps a long synchronous command off a listener's runtime thread.
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::runtime::Handle::current();
        let command_path = subcommand.clone();
        let span = tracing::Span::current();
        let running = self.cancels.enter(&command_id);
        let job = std::thread::Builder::new()
            .name("awman-command".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let _running = running;
                let _span = span.enter();
                let outcome = handle.block_on(
                    std::panic::AssertUnwindSafe(async move {
                        let parts: Vec<_> = command_path.split_whitespace().collect();
                        dispatch.run_command(&parts).await
                    })
                    .catch_unwind(),
                );
                let _ = result_tx.send(outcome);
            });
        let dispatch_outcome = match job {
            Ok(_) => result_rx
                .await
                .unwrap_or_else(|e| Err(Box::new(e) as Box<dyn std::any::Any + Send>)),
            Err(e) => Err(Box::new(e) as Box<dyn std::any::Any + Send>),
        };
        let result = match dispatch_outcome {
            Ok(r) => r,
            Err(panic_payload) => {
                let panic_msg = panic_payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| {
                        panic_payload
                            .downcast_ref::<&'static str>()
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| "command task panicked (unknown payload)".to_string());
                tracing::error!(
                    worker_id = %self.worker_id,
                    command_id = %command_id,
                    "Command task panicked"
                );
                Err(crate::command::error::CommandError::Other(format!(
                    "command panicked: {panic_msg}"
                )))
            }
        };

        // Workflow completion is synchronous inside the frontend, so it is
        // deferred until the tracked output tasks have emitted their final
        // buffered lines. The timeout keeps cancellation from waiting forever
        // if a backend leaves an output sender open.
        wait_for_output_drains(&event_bus, &command_id).await;
        // The command has run to a terminal result: drop the staged body.
        inline_store.remove(&session_id, &command_id);

        // A cancel accepted before push-back begins wins over a clean exit:
        // the cancelled work is not published and the command is `cancelled`.
        // Push already in flight cannot be undone; a cancel received while
        // it runs still determines the final command status below.
        let cancelled_before_push = if command_succeeded_for_push(&result) {
            self.cancelled_by(&secret_id, &lease)
        } else {
            None
        };
        let push_outcome = if command_succeeded_for_push(&result) && cancelled_before_push.is_none()
        {
            match self.store.get_session(&session_id) {
                Ok(Some(record)) => match (baseline, self.push_context(&record, &push_cancel)) {
                    (Err(error), _) | (Ok(_), Err(error)) => Err(error),
                    (Ok(baseline), Ok(mut ctx)) => {
                        ctx.work_item_source = work_item_source.clone();
                        ctx.noted = self.push_note(&record, &ctx);
                        publish_after_success(
                            (*self.engines.git_engine).clone(),
                            record,
                            subcommand.clone(),
                            args.clone(),
                            baseline,
                            ctx,
                            PushEventSink::new(event_bus.sender()),
                        )
                        .await
                        .and_then(|outcome| match outcome {
                            PushBackOutcome::NotConfigured if published => Err(not_configured()),
                            outcome => Ok(outcome),
                        })
                    }
                },
                Ok(None) => Ok(PushBackOutcome::NotConfigured),
                Err(error) => Err(PushBackError::from(crate::engine::error::EngineError::Git(
                    format!("failed to read session push configuration: {error}"),
                ))),
            }
        } else {
            Ok(PushBackOutcome::NotConfigured)
        };
        // The command (and its teardown containers) has finished: close its
        // container credential socket and remove the directory.
        drop(container_git_socket);
        if let Err(error) = &push_outcome {
            tracing::error!(command_id = %command_id, stage = error.stage, code = error.code(), "Push-back failed");
        }

        if let Some(jobs) = &self.jobs {
            if let Err(error) = jobs.set_outputs_mounted(
                &command_id,
                state_writer.finish_output_mounts().outputs_mounted == Some(true),
            ) {
                tracing::warn!(%command_id, %error, "failed to record observed output mount");
            }
        }
        let mut completion =
            QueuedCommandResult::build(&result, &push_outcome, state_writer.finish_output_mounts())
                .with_worktree(state_writer.kept_worktree());
        // An accepted cancellation wins until the terminal row is published,
        // including a request received during automatic push-back.
        if let Some(request) = &cancelled_before_push {
            completion = completion.cancelled(request);
        } else if let Some(request) = self.cancelled_by(&secret_id, &lease) {
            completion = completion.cancelled(&request);
        }
        // This runs before post_execution_check can remove a remote clone.
        let canonical_path = crate::command::dispatch::catalogue::CommandCatalogue::get()
            .canonical_path(&path_parts);
        let collect_git = matches!(
            canonical_path.as_slice(),
            ["exec", "prompt" | "workflow"] | ["chat"]
        ) && !matches!(
            result,
            Err(crate::command::error::CommandError::WorktreeExists { .. })
        );
        let root = state_writer.kept_worktree().unwrap_or(checkout_root);
        let git = Arc::clone(&self.engines.git_engine);
        let git_result = tokio::task::spawn_blocking(move || {
            if collect_git {
                git.command_result(&root, base_sha.as_deref())
            } else {
                Ok(None)
            }
        })
        .await;
        let git_result = match git_result {
            Ok(Ok(value)) => value,
            _ => {
                tracing::warn!(%command_id, "Could not collect command git result");
                None
            }
        };
        completion = completion.map_result(|value| {
            finish_result_fields(
                value,
                &result,
                &path_parts,
                git_result,
                &state_writer.output_dir(),
            );
        });
        // Git collection and output summarization can take time; observe a
        // cancellation accepted during either before publishing the row.
        if let Some(request) = self.cancelled_by(&secret_id, &lease) {
            completion = completion.cancelled(&request);
        }
        if let Some(post) = &self.lease_post_process {
            let result = read_command_result(&completion.result_json).expect("serialized result");
            completion = QueuedCommandResult::from_result(post.process(result).await);
        }
        let exit_code = completion.exit_code;
        let status = completion.status;
        let success = status == CommandStatus::Done;

        if success {
            tracing::info!(
                worker_id = %self.worker_id,
                command_id = %command_id,
                subcommand = %subcommand,
                status = status.as_str(),
                exit_code = ?exit_code,
                success = true,
                "Command execution finished"
            );
        } else {
            tracing::error!(
                worker_id = %self.worker_id,
                command_id = %command_id,
                subcommand = %subcommand,
                status = status.as_str(),
                exit_code = ?exit_code,
                success = false,
                "Command execution finished with failure"
            );
        }

        if let Err(ref e) = result {
            // Text is logged only by the subscriber after bus redaction.
            tracing::error!(command_id = %command_id, stage = e.stage(), code = e.code(), "Command failed");
        }

        // Write final metadata.
        {
            let finished_at = awman_time::Utc::now().to_rfc3339();
            let metadata = serde_json::json!({
                "command_id": command_id,
                "session_id": session_id,
                "subcommand": subcommand,
                "args": args,
                "started_at": cmd.started_at,
                "finished_at": finished_at,
                "exit_code": exit_code,
                "status": status,
                "worker_id": self.worker_id,
                "attempt": cmd.attempt,
            });
            self.write_metadata(&session_id, &command_id, &metadata);
        }

        // Cleanup has finished. Retire its recovery recipe before publishing
        // the terminal row; a crash after this point needs no repeated cleanup.
        // A cancelled run that skipped teardown beside an agent it could not
        // stop keeps the recipe, and its teardown runs once the agent is gone.
        if state_writer.cleanup_kept() {
            tracing::warn!(%command_id, "Cancelled teardown waits for its agent to be gone");
        } else if let Err(error) = self.paths.remove_command_cleanup(&session_id, &command_id) {
            tracing::warn!(%error, "Failed to retire command cleanup recipe");
        }
        // A stop can fail without this command knowing, so nothing else starts
        // in the session before its containers are seen to be gone. That has to
        // be recorded before the terminal row opens the session.
        let may_be_left = status == CommandStatus::Cancelled
            || state_writer.cleanup_kept()
            || owned_runtime.may_have_left_one(!success)
            || self.profile_cleanup_pending(&secret_id);
        if may_be_left && !self.hold_session(&secret_id).await {
            self.leave_to_recovery(&cmd, &completion, &event_bus.sender());
            self.cleanup_event_bus(&command_id).await;
            return;
        }
        context_finish
            .publish(
                &completion,
                &self.store,
                &self.paths,
                &cmd,
                &event_bus.sender(),
            )
            .await;
        self.cleanup_event_bus(&command_id).await;
        self.post_execution_check(&session_id, &command_id).await;
        // A project admission is retired only after terminal publication and
        // owned cleanup. Inspection/storage uncertainty leaves it Started,
        // which remains non-replayable on every restart.
        let retired = (|| -> Result<(), crate::command::error::CommandError> {
            let admissions = crate::data::project::admission::store::AdmissionStore::from_env(
                self.sessions.env(),
            )?;
            if let Some(record) = admissions
                .for_job(&command_id)
                .map_err(crate::command::project::admission::storage)?
            {
                if self
                    .store
                    .get_command(&command_id)?
                    .is_some_and(|row| row.status.is_terminal())
                    && self
                        .paths
                        .read_command_cleanup(&session_id, &command_id)?
                        .is_none()
                    && self
                        .engines
                        .runtime
                        .list_running_with_name_prefix(
                            &super::owned_runtime::command_container_prefix(&command_id),
                        )?
                        .is_empty()
                {
                    admissions
                        .finish(&record.record.binding)
                        .map_err(crate::command::project::admission::storage)?;
                }
            }
            Ok(())
        })();
        if retired.is_err() {
            tracing::warn!(command_id = %command_id, "project admission retained pending owned cleanup");
        }
    }

    /// Whether the agent of one of the command's executions was not seen to end.
    fn profile_cleanup_pending(&self, id: &CommandId) -> bool {
        let automation = crate::data::automation_store::AutomationStore::from_store(&self.store);
        CommandCleanupStore::new(self.store.clone())
            .executions(id)
            .and_then(|executions| {
                for execution in &executions {
                    if automation.profile_cleanup_pending(execution)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .unwrap_or(true)
    }

    /// Whether the session is held until the command's containers are gone.
    async fn hold_session(&self, id: &CommandId) -> bool {
        let cleanups = CommandCleanupStore::new(self.store.clone());
        for attempt in 1..=COMPLETION_WRITE_ATTEMPTS {
            let Err(error) = cleanups.insert(id, CleanupReason::StopNotConfirmed) else {
                return true;
            };
            tracing::error!(command_id = %id, attempt, %error, "Failed to record that a command's containers may be left");
            tokio::time::sleep(COMPLETION_WRITE_RETRY_DELAY).await;
        }
        false
    }

    /// Keep the command `running`, which holds its session, until a restart
    /// recovers it: from the completion that is written here, if that works.
    fn leave_to_recovery(
        &self,
        cmd: &CommandRecord,
        completion: &QueuedCommandResult,
        sender: &super::event_bus::EventBusSender,
    ) {
        sender
            .lifecycle_publisher()
            .abort("the command's cleanup could not be recorded");
        let mut result = read_command_result(&completion.result_json).expect("serialized result");
        // An automation run is recovered from its own records.
        if result.automation.is_none() {
            if session_pushes(&self.store, &cmd.session_id).unwrap_or(false) {
                result.pushed.get_or_insert(None);
            }
            sender.redaction().redact_result(&mut result);
            let redacted = QueuedCommandResult {
                exit_code: completion.exit_code,
                status: completion.status,
                result_json: serde_json::to_string(&result).expect("typed command result"),
            };
            if let Err(error) = self.paths.write_command_completion(
                &cmd.session_id,
                &cmd.id,
                &redacted.sidecar(cmd.attempt),
            ) {
                tracing::error!(command_id = %cmd.id, %error, "Failed to write completion sidecar");
            }
        }
        crate::command::automation::controller::global()
            .release_leases(&CommandId::parse(&cmd.id).expect("persisted command id"));
        sender.require_recovery();
    }

    /// Bounds of this command's push-back: its cancellation token and its
    /// session's transport (the caller credential through the daemon socket
    /// for a `git_auth` session, else the host's own Git configuration).
    fn push_context(
        &self,
        record: &crate::data::fs::api_db::SessionRecord,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<PushBackContext, PushBackError> {
        Ok(PushBackContext {
            cancel: cancel.clone(),
            deadline: None,
            transport: crate::command::session_git_transport::session_transport(
                &self.engines,
                &record.id,
                record.git_auth_kind.as_deref(),
            )?,
            work_item_source: Default::default(),
            noted: None,
            recovered: false,
        })
    }

    /// Tells the workspace snapshots of the session about its push.
    fn push_note(
        &self,
        record: &SessionRecord,
        ctx: &PushBackContext,
    ) -> Option<crate::command::daemon_api::session_snapshots::PushNote> {
        let (work, leases) = self.snapshots.as_ref().zip(self.leases.as_ref())?;
        let git = &self.engines.git_engine;
        work.push_note(
            &self.store,
            leases,
            record,
            git,
            &ctx.transport,
            &ctx.cancel,
        )
    }

    /// Keep what [`capture_baseline`] found with the command's attempt.
    /// `false` if this attempt does not run any more.
    async fn save_baseline(
        &self,
        id: &CommandId,
        attempt: u32,
        baseline: &Result<Option<crate::data::push_recovery::PushBaseline>, PushBackError>,
    ) -> Result<bool, crate::data::error::DataError> {
        let saved = match baseline {
            Ok(Some(baseline)) => SavedPushBaseline::Ready(baseline.clone()),
            Ok(None) => {
                let error = not_configured();
                SavedPushBaseline::failed(error.stage, error.code())
            }
            Err(error) => SavedPushBaseline::failed(error.stage, error.code()),
        };
        let mut result = self.store.save_push_baseline(id, attempt, &saved);
        for _ in 1..COMPLETION_WRITE_ATTEMPTS {
            if result.is_ok() {
                break;
            }
            tokio::time::sleep(COMPLETION_WRITE_RETRY_DELAY).await;
            result = self.store.save_push_baseline(id, attempt, &saved);
        }
        result
    }

    /// The container credential listener of a `git_auth` session's command
    /// (teardown/setup `push_branch`, `pull_branch`). Lives for the command.
    fn container_git_socket(
        &self,
        session_id: &str,
    ) -> Result<
        Option<Arc<crate::engine::git::credential_socket::CacheSocketListener>>,
        crate::command::error::CommandError,
    > {
        let Some(credential) = self.engines.ephemeral_secrets.session_git_auth(session_id) else {
            return Ok(None);
        };
        match crate::engine::git::credential_socket::CacheSocketListener::start(
            &crate::command::session_git_transport::credential_socket_dir(&self.engines),
            Arc::clone(&credential.spec),
            credential.scope.clone(),
        ) {
            Ok(listener) => Ok(Some(Arc::new(listener))),
            Err(error) => {
                let _ = error;
                Err(crate::command::error::CommandError::Other("session_git_auth_unavailable_in_container: could not start the command credential socket".into()))
            }
        }
    }

    /// Complete a command that failed before its log writer started.
    async fn finish_without_log(&self, cmd: &CommandRecord, completion: QueuedCommandResult) {
        let bus = self
            .lease_event_bus
            .clone()
            .unwrap_or_else(|| Arc::new(EventBus::for_attempt(16, cmd.attempt)));
        let id = crate::data::ids::CommandId::parse(&cmd.id).expect("persisted command id");
        self.engines
            .ephemeral_secrets
            .register_session_redaction(&cmd.session_id, &bus.redaction());
        if let Some(secrets) = self.engines.ephemeral_secrets.get(&id) {
            for secret in secrets.values() {
                bus.redaction().add(secret.clone());
            }
        }
        self.event_buses
            .lock()
            .await
            .insert(cmd.id.clone(), Arc::clone(&bus));
        completion
            .publish(&self.store, &self.paths, cmd, &bus.sender())
            .await;
        self.cleanup_event_bus(&cmd.id).await;
        self.post_execution_check(&cmd.session_id, &cmd.id).await;
    }

    /// `metadata.json` has no reader in the tree, so a failed write only warns.
    fn write_metadata(&self, session_id: &str, command_id: &str, metadata: &serde_json::Value) {
        if let Err(error) = self
            .paths
            .write_command_metadata(session_id, command_id, metadata)
        {
            tracing::warn!(%error, session_id, command_id, "Failed to write command metadata");
        }
    }

    async fn cleanup_event_bus(&self, command_id: &str) {
        self.engines
            .ephemeral_secrets
            .remove(&crate::data::ids::CommandId::parse(command_id).expect("persisted command id"));
        // Preserve transport health for late subscribers until explicit recovery/restart.
        if self
            .event_buses
            .lock()
            .await
            .get(command_id)
            .is_some_and(|bus| bus.recovery_required() || bus.handed_over())
        {
            return;
        }
        self.retire_event_bus(command_id);
    }

    /// Late subscribers still get the last events for a moment.
    fn retire_event_bus(&self, command_id: &str) {
        let buses = Arc::clone(&self.event_buses);
        let cmd_id = command_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            buses.lock().await.remove(&cmd_id);
        });
    }

    /// [`ApiSessionLifecycle::after_command`], once the settings profiles of
    /// the session were looked at.
    async fn post_execution_check(&self, session_id: &str, command_id: &str) {
        if let Some(session) = self.sessions.get_by_key(session_id) {
            let snapshot = session.read().await.clone();
            if let Err(error) =
                crate::command::commands::launch_policy::profile_recovery::ProfileRecovery::new(
                    &self.engines,
                )
                .reconcile_repository(&snapshot)
                .await
            {
                tracing::warn!(%error,"profile completion reconciliation remains pending");
            }
        }

        let id = crate::data::ids::CommandId::parse(command_id).expect("persisted command id");
        if let Err(error) = self
            .lifecycle
            .after_command(&self.lifecycle_store, session_id, &id)
            .await
        {
            tracing::error!(worker_id = %self.worker_id, %error, session_id, "Failed to finish closing session");
        }
    }
}

/// A session that pushes, without what that needs.
fn not_configured() -> PushBackError {
    PushBackError::failed("the session has no branch, repository URL or clone to push from")
}

/// A paused/interrupted execution has no process exit code, even though the
/// general command projection maps it to zero. Only a real exit 0 may push.
fn command_succeeded_for_push(
    result: &Result<CommandOutcome, crate::command::error::CommandError>,
) -> bool {
    match result {
        Ok(CommandOutcome::ExecWorkflow(outcome)) => outcome.exit_code == Some(0),
        Ok(CommandOutcome::ExecPrompt(outcome)) => outcome.exit_code == 0,
        _ => false,
    }
}

/// JSON values used by the catalogue's CLI presenters. Agents record their
/// exact status/list/detail/kill value in the frontend instead.
fn catalogue_json(outcome: &CommandOutcome) -> Option<serde_json::Value> {
    match outcome {
        CommandOutcome::Init(outcome) => serde_json::to_value(outcome).ok(),
        CommandOutcome::ProjectSetup(outcome) => serde_json::to_value(outcome).ok(),
        CommandOutcome::Ready(outcome) if outcome.json_requested => Some(outcome.to_legacy_json()),
        CommandOutcome::Squad(outcome) => serde_json::to_value(outcome).ok(),
        // Same typed projection the frontend records; this is the fallback
        // so a profile result is never absent from command data.
        CommandOutcome::Agents(crate::command::commands::agents::AgentsOutcome::Profile(
            outcome,
        )) => Some(outcome.project().data),
        _ => None,
    }
}

/// Subscribe to a per-command event bus and emit `tracing` records for the
/// events an operator cares about — workflow step/phase transitions and the
/// final `CommandStatus`. Container stdout/stderr is excluded (already lands
/// in `output.log`); only structural events are tracing-worthy.
fn spawn_tracing_subscriber(
    mut rx: tokio::sync::broadcast::Receiver<crate::data::execution_event::ExecutionEvent>,
    command_id: String,
    session_id: String,
    subcommand: String,
) {
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => match event.payload {
                    EventPayload::AgentCredentialsChanged { .. } | EventPayload::AgentExecutionReplaced { .. } | EventPayload::AgentState { .. } | EventPayload::AgentIdentity { .. } | EventPayload::AgentTurnStarted { .. } | EventPayload::AgentTurnCompleted { .. } => {},
                    EventPayload::WorkflowStepTransition {
                        step_name,
                        step_index,
                        from_status,
                        to_status,
                    } => match to_status {
                        StepStatusKind::Failed => tracing::error!(
                            command_id = %command_id,
                            session_id = %session_id,
                            subcommand = %subcommand,
                            step_index = step_index,
                            step = %step_name,
                            from = %from_status,
                            to = %to_status,
                            "Workflow step failed"
                        ),
                        StepStatusKind::Cancelled | StepStatusKind::Skipped => tracing::warn!(
                            command_id = %command_id,
                            session_id = %session_id,
                            subcommand = %subcommand,
                            step_index = step_index,
                            step = %step_name,
                            from = %from_status,
                            to = %to_status,
                            "Workflow step did not run"
                        ),
                        _ => tracing::info!(
                            command_id = %command_id,
                            session_id = %session_id,
                            subcommand = %subcommand,
                            step_index = step_index,
                            step = %step_name,
                            from = %from_status,
                            to = %to_status,
                            "Workflow step transition"
                        ),
                    },
                    EventPayload::WorkflowPhaseTransition {
                        phase,
                        step_desc,
                        status,
                    } => {
                        if matches!(
                            status,
                            PhaseStatusKind::Failed | PhaseStatusKind::TeardownFailed
                        ) {
                            tracing::error!(
                                command_id = %command_id,
                                session_id = %session_id,
                                subcommand = %subcommand,
                                phase = %phase,
                                status = %status,
                                desc = %step_desc,
                                "Workflow phase failed"
                            );
                        } else {
                            tracing::info!(
                                command_id = %command_id,
                                session_id = %session_id,
                                subcommand = %subcommand,
                                phase = %phase,
                                status = %status,
                                desc = %step_desc,
                                "Workflow phase transition"
                            );
                        }
                    }
                    EventPayload::CommandStatus {
                        status,
                        exit_code,
                        error,
                        ..
                    } => match status {
                        CommandStatusKind::Done => tracing::info!(
                            command_id = %command_id,
                            session_id = %session_id,
                            subcommand = %subcommand,
                            exit_code = ?exit_code,
                            "Engine reported command status: done"
                        ),
                        _ => tracing::error!(
                            command_id = %command_id,
                            session_id = %session_id,
                            subcommand = %subcommand,
                            status = %status,
                            exit_code = ?exit_code,
                            error = ?error,
                            "Engine reported command status: failure"
                        ),
                    },
                    EventPayload::WorkflowParallelStepLaunched {
                        step_name,
                        step_index,
                        agent,
                        model,
                    } => tracing::info!(
                        command_id = %command_id,
                        session_id = %session_id,
                        subcommand = %subcommand,
                        step_index = step_index,
                        step = %step_name,
                        agent = %agent,
                        model = ?model,
                        "Parallel step launched"
                    ),
                    EventPayload::WorkflowParallelStepExited {
                        step_name,
                        step_index,
                        exit_code,
                    } => tracing::info!(
                        command_id = %command_id,
                        session_id = %session_id,
                        subcommand = %subcommand,
                        step_index = step_index,
                        step = %step_name,
                        exit_code = exit_code,
                        "Parallel step exited"
                    ),
                    EventPayload::WorkflowParallelGroupFinished => tracing::info!(
                        command_id = %command_id,
                        session_id = %session_id,
                        subcommand = %subcommand,
                        "Parallel group finished"
                    ),
                    EventPayload::Done => break,
                    EventPayload::StdoutLine(_)
                    | EventPayload::StderrLine(_)
                    | EventPayload::StatusMessage { .. }
                    | EventPayload::StepActivity { .. }
                    // WI 0145: retries are client events, like status lines.
                    | EventPayload::PushRetry { .. }
                    | EventPayload::WorkflowPrerequisites { .. }
                    // WI 0163: stale-image warnings are client events.
                    | EventPayload::ImageStale(_)
                    | EventPayload::WorkflowState(_) => {}
                    // WI 0141 status and terminal events are for clients, not the
                    // daemon log (terminals-api owns any logging it wants here).
                    EventPayload::ProgramStatus { .. }
                    | EventPayload::TerminalOpened { .. }
                    | EventPayload::TerminalClosed { .. }
                    | EventPayload::TerminalControl { .. }
                    | EventPayload::TerminalViewerDetached { .. } => {}
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        command_id = %command_id,
                        lagged = n,
                        "Tracing subscriber lagged"
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Every terminal path, including a panic, finalizes the attempt's snapshot.
struct ContextFinishGuard(Option<crate::command::context::change_tracker::ContextChangeTracker>);
impl ContextFinishGuard {
    async fn publish(
        &mut self,
        completion: &QueuedCommandResult,
        store: &SqliteSessionStore,
        paths: &ApiPaths,
        command: &CommandRecord,
        events: &crate::command::commands::api_server::event_bus::EventBusSender,
    ) {
        self.finish();
        completion.publish(store, paths, command, events).await;
    }
    fn finish(&mut self) {
        if let Some(tracker) = self.0.take() {
            tracker.finish();
        }
    }
}
impl Drop for ContextFinishGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod cancelled_result_tests {
    use super::*;
    use crate::data::command_status::CANCELLED_EXIT_CODE;

    fn cancelled_with(exit_code: Option<i32>) -> (QueuedCommandResult, CommandResult) {
        let completion = QueuedCommandResult::new(
            &Err(crate::command::error::CommandError::Aborted),
            &Ok(PushBackOutcome::NotConfigured),
        )
        .map_result(|result| result.exit_code = exit_code)
        .cancelled(&CancelRequest {
            requested_at: "2026-01-01T00:00:00Z".into(),
            reason: crate::data::command_status::CancelReason::Requested,
        });
        let result = read_command_result(&completion.result_json).unwrap();
        (completion, result)
    }

    #[test]
    fn a_cancelled_command_follows_the_one_session_exit_rule() {
        // A clean, missing or cancel-seeded exit is the cancelled exit code.
        for exit in [Some(0), None, Some(CANCELLED_EXIT_CODE)] {
            let (completion, result) = cancelled_with(exit);
            assert_eq!(result.exit_code, Some(CANCELLED_EXIT_CODE), "{exit:?}");
            assert_eq!(completion.exit_code, CANCELLED_EXIT_CODE);
            assert_eq!(completion.status, CommandStatus::Cancelled);
            assert_eq!(result.outcome, Some(CommandStatusKind::Cancelled));
            let failure = result.failure.unwrap();
            assert_eq!(failure.code, failure_codes::CANCELLED);
        }
        // An agent's own nonzero exit is kept.
        let (completion, result) = cancelled_with(Some(137));
        assert_eq!(result.exit_code, Some(137));
        assert_eq!(completion.exit_code, 137);
        assert_eq!(result.outcome, Some(CommandStatusKind::Cancelled));
        assert_eq!(result.failure.unwrap().code, failure_codes::CANCELLED);
    }
}

#[cfg(test)]
mod command_secrets_tests {
    use super::*;

    #[tokio::test]
    async fn terminal_publication_freezes_context_before_cleanup_or_later_writes() {
        use crate::data::{
            context::{CommandContextRecord, ContextKey},
            session::{RepoContextBinding, Session, SessionOpenOptions},
        };
        let sandbox = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component("command::queue_worker::terminal_publication_freezes_context_before_cleanup_or_later_writes"));
        let env = crate::data::config::env::EnvSnapshot::from_instance_env(
            sandbox
                .env()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
            sandbox.work().to_path_buf(),
            vec![],
        );
        let paths = ApiPaths::from_root(sandbox.work().join("api"));
        let store = SqliteSessionStore::open_from_paths(&paths).unwrap();
        let sid = crate::data::ids::WorkerSessionId::new();
        let cid = crate::data::ids::CommandId::new();
        store
            .insert_session(
                sid.as_str(),
                sandbox.work().to_str().unwrap(),
                &awman_time::Utc::now().to_rfc3339(),
            )
            .unwrap();
        store
            .enqueue_command(cid.as_str(), sid.as_str(), "exec prompt", "[]", "unused")
            .unwrap();
        let command = store.claim_next_command("worker").unwrap().unwrap();
        let mut session = Session::open_at_directory_root(
            sandbox.work().to_path_buf(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let key = ContextKey::parse("terminal").unwrap();
        session.set_repo_context(RepoContextBinding::Keyed(key.clone()));
        let resolver = crate::data::fs::context_dirs::ContextDirResolver::from_env(&env).unwrap();
        let dir = resolver.keyed_repo_dir(&key);
        std::fs::create_dir_all(&dir).unwrap();
        let tracker = crate::command::context::change_tracker::ContextChangeTracker::begin(
            &paths,
            &session,
            &crate::engine::git::GitEngine::with_env(env),
            sid.as_str(),
            cid.as_str(),
            command.attempt,
        );
        let mut guard = ContextFinishGuard(Some(tracker));
        std::fs::write(dir.join("first"), b"first job").unwrap();
        let bus = EventBus::new(32);
        let mut events = bus.subscribe();
        let completion = QueuedCommandResult::from_result(crate::data::fs::api_db::CommandResult {
            outcome: Some(crate::data::execution_event::CommandStatusKind::Done),
            exit_code: Some(0),
            ..Default::default()
        });
        // This is the same boundary execute_command uses, before awaited log
        // draining and session cleanup. Keep the guard alive across the barrier.
        guard
            .publish(&completion, &store, &paths, &command, &bus.sender())
            .await;
        let terminal = events.try_recv().unwrap();
        assert!(matches!(
            terminal.payload,
            EventPayload::CommandStatus { .. }
        ));
        assert!(store
            .get_command(cid.as_str())
            .unwrap()
            .unwrap()
            .status
            .is_terminal());
        let persisted = CommandContextRecord::read_final(&paths, sid.as_str(), cid.as_str())
            .unwrap()
            .unwrap();
        assert!(
            matches!(&persisted, CommandContextRecord::Final { changes, .. } if changes.len() == 1 && changes[0].path == "first")
        );
        std::fs::write(dir.join("next"), b"next job").unwrap();
        drop(guard);
        assert_eq!(
            CommandContextRecord::read_final(&paths, sid.as_str(), cid.as_str()).unwrap(),
            Some(persisted)
        );
    }

    #[tokio::test]
    async fn completion_row_sidecar_and_rebuilt_terminal_events_are_redacted() {
        let sandbox = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component("command::queue_worker::completion_row_sidecar_and_rebuilt_terminal_events_are_redacted"));
        let secret = "test-secret-persist";
        sandbox.redact(secret);
        let paths = ApiPaths::from_root(sandbox.work().join("api"));
        let store = SqliteSessionStore::open_from_paths(&paths).unwrap();
        let sid = crate::data::ids::WorkerSessionId::new();
        let cid = crate::data::ids::CommandId::new();
        store
            .insert_session(
                sid.as_str(),
                sandbox.work().to_str().unwrap(),
                &awman_time::Utc::now().to_rfc3339(),
            )
            .unwrap();
        paths
            .prepare_command_dir(sid.as_str(), cid.as_str())
            .unwrap();
        store
            .enqueue_command(cid.as_str(), sid.as_str(), "exec prompt", "[]", "unused")
            .unwrap();
        let command = store.claim_next_command("worker").unwrap().unwrap();
        let bus = EventBus::new(16);
        bus.redaction()
            .add(crate::data::secret::SecretString::new(secret));
        let completion = QueuedCommandResult::build(
            &Err(crate::command::error::CommandError::Other(secret.into())),
            &Ok(PushBackOutcome::NotConfigured),
            ResultContributions {
                final_message: Some(secret.into()),
                ..Default::default()
            },
        );
        store.with_conn(|conn| { conn.execute_batch("CREATE TRIGGER fail_completion BEFORE UPDATE ON commands BEGIN SELECT RAISE(FAIL, 'fixture'); END;")?; Ok(()) }).unwrap();
        completion
            .publish(&store, &paths, &command, &bus.sender())
            .await;
        assert!(
            bus.recovery_required(),
            "permanent persistence failure reaches the transport health surface"
        );
        assert!(!store
            .get_command(cid.as_str())
            .unwrap()
            .unwrap()
            .status
            .is_terminal());
        let sidecar = paths
            .read_command_completion(sid.as_str(), cid.as_str())
            .unwrap()
            .unwrap();
        assert!(!sidecar.result_json.contains(secret));
        assert!(sidecar.result_json.contains("***"));
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER fail_completion")?;
                Ok(())
            })
            .unwrap();
        let bus = EventBus::new(16);
        bus.redaction()
            .add(crate::data::secret::SecretString::new(secret));
        completion
            .publish(&store, &paths, &command, &bus.sender())
            .await;
        let row = store.get_command(cid.as_str()).unwrap().unwrap();
        assert!(!row.result.as_ref().unwrap().contains(secret));
        assert!(!serde_json::to_string(&terminal_payload(&row))
            .unwrap()
            .contains(secret));
        CommandLogWriter::append_terminal(&paths, &row, &store, terminal_payload(&row)).unwrap();
        for path in [
            paths.command_events_log_path(sid.as_str(), cid.as_str()),
            paths.command_log_path(sid.as_str(), cid.as_str()),
        ] {
            assert!(!std::fs::read_to_string(path).unwrap().contains(secret));
        }
    }
}

#[cfg(test)]
mod automation_completion_tests {
    use super::*;
    use crate::command::automation::{
        controller::AutomationHost, launch::HeadlessRun, results::HeadlessObservation,
    };
    use crate::data::automation::{AutomationState, CleanupStatus, StatusSource, StatusSupport};
    use crate::data::automation_records::{AutomationSnapshot, ExecutionProfileBinding};
    use crate::data::automation_store::AutomationStore;
    use crate::data::fs::api_command_log::OrderedCommandLog;
    use crate::data::ids::{CommandId, ExecutionId, WorkerSessionId};
    use crate::data::settings_profile::{NativeSessionId, SettingsProfileName};

    struct FlushOnce {
        log: OrderedCommandLog,
        armed: bool,
        completion: bool,
    }
    impl crate::data::fs::api_command_log::EventLog for FlushOnce {
        fn append(
            &mut self,
            event: &crate::data::execution_event::ExecutionEvent,
        ) -> std::io::Result<()> {
            self.completion |= matches!(event.payload, EventPayload::AgentTurnCompleted { .. });
            self.log.append(event)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            if self.armed && self.completion {
                self.armed = false;
                Err(std::io::Error::other("injected completion flush failure"))
            } else {
                self.log.flush()
            }
        }
    }
    #[tokio::test]
    async fn verified_chat_and_failed_cleanup_finalize_through_worker_without_restart() {
        for (cleanup_fails, storage_fault) in [
            (false, "none"),
            (true, "none"),
            (false, "flush"),
            (false, "commit"),
        ] {
            let s = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component("queue_worker::verified_chat_and_failed_cleanup_finalize_through_worker_without_restart"));
            let db = Arc::new(SqliteSessionStore::open(&s.tmp().join("db")).unwrap());
            CommandLifecycleStore::open(db.clone()).unwrap();
            let sid = WorkerSessionId::new();
            let cid = CommandId::new();
            db.insert_session(
                sid.as_str(),
                s.work().to_str().unwrap(),
                &awman_time::Utc::now().to_rfc3339(),
            )
            .unwrap();
            db.insert_running_lease_command(cid.as_str(), sid.as_str(), "chat", "[]", false)
                .unwrap();
            let store = AutomationStore::open(db.clone()).unwrap();
            let paths = ApiPaths::from_root(s.tmp().join("api"));
            let bus = EventBus::new(64);
            bus.set_log_writer(Ok(Box::new(FlushOnce {
                log: OrderedCommandLog::open(&paths, sid.as_str(), cid.as_str()).unwrap(),
                armed: storage_fault == "flush",
                completion: false,
            })));
            let mut received = bus.subscribe_ordered();
            let fixture: serde_json::Value = serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/terminal-frames.json"
            )))
            .unwrap();
            let mut snapshot: AutomationSnapshot =
                serde_json::from_value(fixture["automation_examples"]["snapshot"].clone()).unwrap();
            snapshot.execution_id = ExecutionId::new();
            snapshot.state = AutomationState::Starting;
            snapshot.revision = 0;
            snapshot.active_turn_id = None;
            snapshot.native_session_id = None;
            snapshot.status_support = StatusSupport::None;
            snapshot.status_source = StatusSource::None;
            let eid = snapshot.execution_id.clone();
            let profile_binding = ExecutionProfileBinding {
                repository_key: "123456789abcdef0".into(),
                root_sha256: "123456789abcdef0".repeat(4),
                provider: snapshot.provider.clone(),
                name: SettingsProfileName::parse("fixture").unwrap(),
            };
            let mut run = HeadlessRun::reserve(
                AutomationHost {
                    store: store.clone(),
                    command_id: cid.clone(),
                    attempt: 1,
                    owner_key: "uid:fixture".into(),
                    events: Some(bus.sender().lifecycle_publisher()),
                    finished: None,
                },
                snapshot,
                profile_binding,
                "fixture".into(),
                None,
                &Default::default(),
                "one turn",
            )
            .unwrap();
            store.begin_profile_cleanup(&eid).unwrap();
            run.launching().unwrap();
            run.running().unwrap();
            if storage_fault == "commit" {
                db.with_conn(|c| { c.execute_batch("CREATE TRIGGER fail_result BEFORE UPDATE OF result ON commands BEGIN SELECT RAISE(ABORT,'completion write failed'); END;")?; Ok(()) }).unwrap();
            }
            let finished = run.finish_observed(
                &HeadlessObservation {
                    identity: Some(NativeSessionId::parse("session-1").unwrap()),
                    outcome: Some(Ok(Some("verified answer".into()))),
                    protocol_error: None,
                },
                Ok(0),
                false,
            );
            if storage_fault == "commit" {
                db.with_conn(|c| {
                    c.execute_batch("DROP TRIGGER fail_result")?;
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(
                finished.automation.completion_verified,
                storage_fault == "none"
            );
            store.finish_profile_cleanup(&eid, !cleanup_fails).unwrap();
            let outcome = if storage_fault != "none" {
                Err(crate::command::error::CommandError::Data(
                    crate::data::error::DataError::Other("storage_error".into()),
                ))
            } else if cleanup_fails {
                Err(crate::command::automation::launch::cleanup_unconfirmed(
                    &finished,
                    None,
                    "export failed",
                ))
            } else {
                Ok(CommandOutcome::Chat(
                    crate::command::commands::chat::ChatOutcome {
                        automation: Some(finished.automation.clone()),
                        automation_final_message: finished.final_message.clone(),
                        agent: "claude".into(),
                        exit_code: 0,
                    },
                ))
            };
            let mut completion =
                QueuedCommandResult::new(&outcome, &Ok(PushBackOutcome::NotConfigured));
            completion = completion.map_result(|r| {
                finish_result_fields(r, &outcome, &["chat"], None, &s.tmp().join("output"))
            });
            let command = db.get_command(cid.as_str()).unwrap().unwrap();
            completion
                .publish(&db, &paths, &command, &bus.sender())
                .await;
            let saved = db.get_command(cid.as_str()).unwrap().unwrap();
            assert_eq!(
                saved.status,
                if cleanup_fails || storage_fault == "commit" {
                    CommandStatus::Error
                } else {
                    CommandStatus::Done
                },
                "storage fault: {storage_fault}; cleanup failed: {cleanup_fails}"
            );
            let result: CommandResult =
                serde_json::from_str(saved.result.as_deref().unwrap()).unwrap();
            assert_eq!(result.final_message, None);
            assert_eq!(
                result.automation.unwrap().cleanup_status,
                if cleanup_fails || storage_fault == "commit" {
                    CleanupStatus::Pending
                } else {
                    CleanupStatus::Complete
                }
            );
            let events: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).collect();
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e.payload, EventPayload::Done))
                    .count(),
                1
            );
            assert!(matches!(
                events[events.len() - 2].payload,
                EventPayload::CommandStatus { .. }
            ));
            assert!(
                recover_automation_executions(&db, &paths, &Default::default())
                    .unwrap()
                    .is_empty()
            );
            drop(received);
            drop(bus);
            drop(store);
            drop(db);
            s.finish();
        }
    }

    /// The end of a prompt that awman pushes could not be logged. What became
    /// of its push is kept if that was decided. Otherwise its recovery decides
    /// it, and tells those who still listen.
    #[tokio::test]
    async fn an_in_process_repair_never_forgets_a_push() {
        use crate::data::fs::api_db::{failure_stages, NewSessionRow, PushedRef};
        use crate::data::session_setup_event::SessionSetupStatus;
        let pushed = PushedRef {
            remote: "origin".into(),
            branch: "work".into(),
            sha: "a1".repeat(20),
        };
        let refused = || PushBackError::failed("refused");
        for push in [
            None,
            Some(Ok(PushBackOutcome::Pushed(pushed.clone()))),
            Some(Err(refused())),
        ] {
            let s =
                awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
                    "queue_worker::an_in_process_repair_never_forgets_a_push",
                ));
            let db = Arc::new(SqliteSessionStore::open(&s.tmp().join("db")).unwrap());
            CommandLifecycleStore::open(db.clone()).unwrap();
            let (sid, cid) = (WorkerSessionId::new(), CommandId::new());
            let work = s.work().to_path_buf();
            let clone = work.to_str().unwrap();
            db.insert_session_full(NewSessionRow {
                id: sid.as_str(),
                workdir: clone,
                created_at: &awman_time::Utc::now().to_rfc3339(),
                setup_status: SessionSetupStatus::Ready,
                kind: crate::data::session::SessionKind::Remote,
                cloned_path: Some(clone),
            })
            .unwrap();
            db.with_conn(|c| Ok(c.execute("UPDATE sessions SET push = 1", [])?))
                .unwrap();
            db.enqueue_command(cid.as_str(), sid.as_str(), "exec prompt", "[]", "/log")
                .unwrap();
            let command = db.claim_next_command("worker").unwrap().unwrap();
            let store = AutomationStore::open(db.clone()).unwrap();
            let paths = ApiPaths::from_root(s.tmp().join("api"));
            let bus = EventBus::new(64);
            bus.set_log_writer(Ok(Box::new(FlushOnce {
                log: OrderedCommandLog::open(&paths, sid.as_str(), cid.as_str()).unwrap(),
                armed: true,
                completion: false,
            })));
            let fixture: serde_json::Value = serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/terminal-frames.json"
            )))
            .unwrap();
            let mut snapshot: AutomationSnapshot =
                serde_json::from_value(fixture["automation_examples"]["snapshot"].clone()).unwrap();
            snapshot.execution_id = ExecutionId::new();
            snapshot.state = AutomationState::Starting;
            snapshot.revision = 0;
            snapshot.active_turn_id = None;
            snapshot.native_session_id = None;
            snapshot.status_support = StatusSupport::None;
            snapshot.status_source = StatusSource::None;
            let profile_binding = ExecutionProfileBinding {
                repository_key: "123456789abcdef0".into(),
                root_sha256: "123456789abcdef0".repeat(4),
                provider: snapshot.provider.clone(),
                name: SettingsProfileName::parse("fixture").unwrap(),
            };
            let mut run = HeadlessRun::reserve(
                AutomationHost {
                    store: store.clone(),
                    command_id: cid.clone(),
                    attempt: 1,
                    owner_key: "uid:fixture".into(),
                    events: Some(bus.sender().lifecycle_publisher()),
                    finished: None,
                },
                snapshot,
                profile_binding,
                "fixture".into(),
                None,
                &Default::default(),
                "one turn",
            )
            .unwrap();
            run.launching().unwrap();
            run.running().unwrap();
            run.finish_observed(
                &HeadlessObservation {
                    identity: Some(NativeSessionId::parse("session-1").unwrap()),
                    outcome: Some(Ok(Some("verified answer".into()))),
                    protocol_error: None,
                },
                Ok(0),
                false,
            );
            // The worker saw the failed write as the end of the command,
            // before or after it pushed.
            let failed = Err(CommandError::Data(crate::data::error::DataError::Other(
                "storage_error".into(),
            )));
            let decided = push.is_some();
            let failed_push = matches!(push, Some(Err(_)));
            let completion = QueuedCommandResult::new(
                &failed,
                &push.unwrap_or(Ok(PushBackOutcome::NotConfigured)),
            );
            completion
                .publish(&db, &paths, &command, &bus.sender())
                .await;
            assert_eq!(db.is_push_deferred(&cid).unwrap(), !decided);
            assert_eq!(bus.handed_over(), !decided);
            assert!(!bus.recovery_required());
            let saved = db.get_command(cid.as_str()).unwrap().unwrap();
            let result = read_command_result(saved.result.as_deref().unwrap()).unwrap();
            if decided {
                let failure = result.failure.map(|failure| failure.stage);
                let expected = failed_push.then(|| failure_stages::PUSH.to_owned());
                assert_eq!(failure, expected);
                assert_eq!(result.pushed, Some((!failed_push).then(|| pushed.clone())));
                assert!(saved.status.is_terminal());
            } else {
                assert_eq!(saved.status, CommandStatus::Running);
                assert_eq!(CommandCleanupStore::new(db.clone()).count().unwrap(), 1);
                // Another start leaves it to its recovery, too.
                recover_automation_executions(&db, &paths, &Default::default()).unwrap();
                assert!(db.is_push_deferred(&cid).unwrap());
            }
            drop(bus);
            drop(store);
            drop(db);
            s.finish();
        }
    }
}
