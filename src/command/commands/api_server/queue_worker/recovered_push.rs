//! Finishes the push of a command that had ended when awman stopped.
//!
//! [`recover_automation_executions`](super::recover_automation_executions)
//! leaves such a command `running`. It is ended here, by the same push as
//! that of a live command, and never by running anything of it again. Every
//! step can be repeated: the remote is asked before each push, and a recorded
//! completion is applied without Git.
use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::*;
use crate::command::commands::api_server::inline_work_item::InlineWorkItemStore;
use crate::command::session_create::branch_name_problem;
use crate::command::session_git_transport::check_session_credentials;
use crate::data::automation_store::AutomationStore;
use crate::data::error::DataError;
use crate::data::fs::api_command_log::OrderedCommandLog;
use crate::data::push_recovery::PushBaseline;
use crate::data::session_status::SessionStatus;

/// For one try to push, all its retries included.
const PUSH_BUDGET: Duration = Duration::from_secs(180);

/// What is known about the containers of the command, which can write to the
/// clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneAccess {
    /// Nothing yet.
    Unknown,
    /// They are gone.
    Confirmed,
    /// That can't be found out in time.
    Unavailable,
}

/// The token of a command while its push is recovered.
struct Recovering<'a> {
    cancels: &'a TokenRegistry,
    id: &'a str,
    token: CancellationToken,
}

impl Drop for Recovering<'_> {
    fn drop(&mut self) {
        // Ends a Git process that still runs.
        self.token.cancel();
        self.cancels.unregister(self.id);
    }
}

impl<F: ApiCommandFrontendFactory> QueueWorker<F> {
    /// End `id` if its push is still due. `false` if that needs a clone that
    /// nothing else writes to. After an error the push stays due, and this
    /// can be called again.
    pub(crate) async fn finish_recovered_push(
        &self,
        id: &CommandId,
        access: CloneAccess,
    ) -> Result<bool, CommandError> {
        let Some(command) = self.store.get_command(id.as_str())? else {
            return Ok(true);
        };
        // The worker that ran it still ends its own work.
        if self.cancels.is_owned(id.as_str()) {
            return Ok(false);
        }
        if !self.store.is_push_deferred(id)? {
            return self.repair_end(&command);
        }
        let automation = AutomationStore::from_store(&self.store);
        let execution = automation
            .current_execution(id)?
            .ok_or_else(|| lost_record("the execution"))?;
        let _authority = automation.acquire_lease(&execution.execution_id)?;
        let owner = Recovering {
            cancels: &self.cancels,
            id: id.as_str(),
            token: self.cancels.register(id.as_str()),
        };

        let damaged = match finalize_running_from_sidecar(&self.store, &self.paths, &command) {
            Ok(true) => {
                self.recovered(id).await?;
                return Ok(true);
            }
            Ok(false) => {
                if !self.store.is_push_deferred(id)? {
                    return Ok(true);
                }
                if !matches!(
                    self.paths
                        .read_command_completion(&command.session_id, id.as_str()),
                    Ok(None)
                ) {
                    return Err(lost_record("the recorded completion"));
                }
                self.paths
                    .has_command_completion_aside(&command.session_id, id.as_str())
            }
            Err(error @ DataError::Sqlite(_)) => return Err(error.into()),
            Err(error) => {
                tracing::error!(command_id = %id, %error, "Failed to apply completion sidecar; the command ends as lost");
                self.paths
                    .set_command_completion_aside(&command.session_id, id.as_str())?;
                true
            }
        };

        // A lease that ended needs no record to stop this.
        let lease = match self.permit(&command) {
            Ok(lease) => lease,
            Err(CommandError::LeaseLost | CommandError::LeaseRequired) => {
                let reason = self
                    .leases
                    .as_ref()
                    .zip(command.lease_epoch)
                    .map_or(CancelReason::LeaseLost, |(leases, epoch)| {
                        leases.why_ended(&command.session_id, epoch as u64)
                    });
                let stopped = Some(CancelRequest {
                    requested_at: awman_time::Utc::now().to_rfc3339(),
                    reason,
                });
                return self.end_recovered(id, damaged, stopped, None).await;
            }
            Err(error) => return Err(error),
        };
        let _stops_with_lease = lease.as_ref().map(|lease| {
            let (fenced, cancel) = (lease.fenced(), owner.token.clone());
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                fenced.cancelled().await;
                cancel.cancel();
            }))
        });
        let end = recovered_end(
            &self.store,
            &self.paths,
            &automation,
            id,
            damaged,
            self.lifecycle_store
                .cancel_request(id)?
                .or_else(|| lease.as_ref()?.fence_reason().map(cancelled_by_lease)),
        )?;
        let Some(end) = end else { return Ok(true) };
        if !end.owes_push {
            return self
                .end_recovered(id, damaged, self.cancelled_by(id, &lease), None)
                .await;
        }
        let session = end
            .session
            .as_ref()
            .ok_or_else(|| lost_record("the session"))?;
        let push = match self.pushable(&command, session)? {
            Err(error) => Err(error),
            Ok(_) if access == CloneAccess::Unknown => return Ok(false),
            Ok(_) if access == CloneAccess::Unavailable => Err(PushBackError::failed(
                "awman restarted before it pushed the command's work, and could not confirm that nothing of the command still writes to the clone",
            )),
            Ok(baseline) => {
                // Nothing is pushed for a result that could not be recorded.
                let completion = end.completion();
                self.store.with_conn(|conn| {
                    crate::data::automation_store::validate_command_result(
                        conn,
                        id.as_str(),
                        Some(&completion.result_json),
                    )
                })?;
                let push = self
                    .push_recovered(&command, session, baseline, &owner.token)
                    .await;
                // Stopped, but not for a reason that ends the command: awman
                // or its worker stops. Git can report that as any failure.
                if push.is_err()
                    && owner.token.is_cancelled()
                    && self.cancelled_by(id, &lease).is_none()
                {
                    return Err(CommandError::Other("the push was stopped".into()));
                }
                push.map_err(safe_failure)
            }
        };
        let push = push.and_then(|outcome| match outcome {
            PushBackOutcome::NotConfigured => Err(not_configured()),
            outcome => Ok(outcome),
        });
        if let Err(error) = &push {
            tracing::error!(command_id = %id, stage = error.stage, code = error.code(), "The push of an ended command failed after a restart");
        }
        // From here on the end of the lease leaves the completion alone.
        let sealed = self.store.seal_completion(id)?.map(|reason| CancelRequest {
            requested_at: awman_time::Utc::now().to_rfc3339(),
            reason,
        });
        let stopped = self.cancelled_by(id, &lease).or(sealed);
        self.end_recovered(id, damaged, stopped, Some(push)).await
    }

    /// The baseline to push from, or why nothing can be pushed. Does not use
    /// Git, so it needs no access to the clone.
    fn pushable(
        &self,
        command: &CommandRecord,
        session: &SessionRecord,
    ) -> Result<Result<PushBaseline, PushBackError>, DataError> {
        // Never with another credential than that of the caller.
        if let Err(error) =
            check_session_credentials(&self.engines, &session.id, session.git_auth_kind.as_deref())
        {
            return Ok(Err(error.into()));
        }
        let id = CommandId::parse(&command.id).expect("persisted command id");
        let baseline = match self.store.push_baseline(&id, command.attempt)? {
            Some(SavedPushBaseline::Ready(baseline)) => baseline,
            Some(SavedPushBaseline::Failed { stage, code }) => {
                return Ok(Err(PushBackError::known(
                    &stage,
                    &code,
                    "the branch could not be read before the command ran, so its work was not pushed",
                )))
            }
            None => {
                return Ok(Err(PushBackError::failed(
                    "awman restarted before it pushed the command's work, and the state of the branch before the command is not known",
                )))
            }
        };
        Ok(match self.unusable_clone(session) {
            Some(why) => Err(PushBackError::failed(format!(
                "awman restarted before it pushed the command's work, and {why}"
            ))),
            None => Ok(baseline),
        })
    }

    /// Why the session's clone can't be pushed from, if so.
    fn unusable_clone(&self, session: &SessionRecord) -> Option<&'static str> {
        if session.status == SessionStatus::Closed {
            return Some("the session is closed");
        }
        let (Some(branch), Some(clone), Some(url)) =
            (&session.branch, &session.cloned_path, &session.repo_url)
        else {
            return Some("the session has no branch, repository URL or clone to push from");
        };
        if branch.is_empty() || branch_name_problem(branch).is_some() {
            return Some("the session's branch has no valid name");
        }
        let clone = Path::new(clone);
        let is_directory =
            |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_dir());
        if !is_directory(clone) || !is_directory(&clone.join(".git")) {
            return Some("the session's clone is gone");
        }
        // What the session was created with, and nothing that replaced it.
        let expected =
            crate::data::checkout_paths::clone_path(&self.paths.session_dir(&session.id), url);
        let expected_name = expected.file_name().map(ToOwned::to_owned);
        let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        };
        let parent_is_ours = clone
            .parent()
            .is_some_and(|parent| same(parent, &self.paths.session_dir(&session.id)));
        if !parent_is_ours
            || clone.file_name().map(ToOwned::to_owned) != expected_name
            || !same(clone, Path::new(&session.workdir))
        {
            return Some("the session's clone is not where awman made it");
        }
        None
    }

    async fn push_recovered(
        &self,
        command: &CommandRecord,
        session: &SessionRecord,
        baseline: PushBaseline,
        cancel: &CancellationToken,
    ) -> Result<PushBackOutcome, PushBackError> {
        let mut ctx = self.push_context(session, cancel)?;
        ctx.recovered = true;
        ctx.deadline = Some(awman_time::Utc::now() + PUSH_BUDGET);
        ctx.noted = self.push_note(session, &ctx);
        if let Some(session) = self.sessions.get_by_key(&session.id) {
            let source = session.read().await.effective_config().work_item_source();
            ctx.work_item_source = source.unwrap_or_default();
        }
        // The events of the retries follow what the attempt logged before.
        let bus = EventBus::for_attempt(16, command.attempt);
        bus.set_log_writer(
            OrderedCommandLog::open(&self.paths, &command.session_id, &command.id)
                .map(|w| Box::new(w) as Box<dyn crate::data::fs::api_command_log::EventLog>),
        );
        let logged = self
            .paths
            .read_command_events(&command.session_id, &command.id);
        let next = logged
            .iter()
            .filter(|event| event.attempt == command.attempt)
            .map(|event| event.sequence + 1)
            .max();
        bus.resume_at(next.unwrap_or(0));
        publish_after_success(
            (*self.engines.git_engine).clone(),
            session.clone(),
            command.subcommand.clone(),
            command.decode_args().unwrap_or_default(),
            Some(baseline),
            ctx,
            PushEventSink::retries_only(bus.sender()),
        )
        .await
    }

    /// Record the end of a command whose push is resolved, or not owed after
    /// all: first beside the row, so that no later try uses Git again.
    async fn end_recovered(
        &self,
        id: &CommandId,
        damaged: bool,
        stopped: Option<CancelRequest>,
        push: Option<Result<PushBackOutcome, PushBackError>>,
    ) -> Result<bool, CommandError> {
        let automation = AutomationStore::from_store(&self.store);
        let end = recovered_end(&self.store, &self.paths, &automation, id, damaged, stopped)?;
        let Some(mut end) = end else { return Ok(true) };
        match push {
            Some(push) if end.owes_push => end.apply_push(&push),
            // A cancel does not undo what is pushed already.
            Some(Ok(PushBackOutcome::Pushed(pushed))) => end.result.pushed = Some(Some(pushed)),
            None if end.owes_push => return Err(lost_record("why the command ended")),
            _ => {}
        }
        let session = &end.command.session_id;
        let original = end.completion();
        let completion = self.store.record_push_completion(id, |request| {
            let completion = match request {
                Some(request) => QueuedCommandResult::from_result(end.result)
                    .cancelled(&request)
                    .sidecar(end.command.attempt),
                None => original,
            };
            self.paths
                .write_command_completion(session, id.as_str(), &completion)?;
            Ok(completion)
        })?;
        let mut attempts_left = COMPLETION_WRITE_ATTEMPTS;
        loop {
            attempts_left -= 1;
            match self
                .store
                .finalize_running_command(id.as_str(), &completion)
            {
                Ok(true) => break,
                Ok(false) if !self.store.is_push_deferred(id)? => break,
                Ok(false) if attempts_left == 0 => return Err(lost_record("the command's end")),
                Err(error) if attempts_left == 0 => return Err(error.into()),
                _ => tokio::time::sleep(COMPLETION_WRITE_RETRY_DELAY).await,
            }
        }
        finalize_unowned_command(&self.store, &self.paths, id.as_str())?;
        remove_applied_sidecar(&self.paths, session, id.as_str());
        tracing::info!(command_id = %id, status = %completion.status, "Ended a command whose push was still due");
        self.recovered(id).await?;
        Ok(true)
    }

    /// Log the end of a command whose row was written, but not its events.
    fn repair_end(&self, command: &CommandRecord) -> Result<bool, CommandError> {
        let (session, id) = (&command.session_id, &command.id);
        // Another process can still write the end of a pulled command.
        if command.status.is_terminal()
            && command.worker_id.as_deref() != Some(crate::command::recovery::PULLED)
            && !matches!(self.paths.read_command_completion(session, id), Ok(None))
        {
            finalize_unowned_command(&self.store, &self.paths, id)?;
            remove_applied_sidecar(&self.paths, session, id);
        }
        Ok(true)
    }

    /// Tell this process about the end, and drop what the command still had.
    async fn recovered(&self, id: &CommandId) -> Result<(), CommandError> {
        let Some(command) = self.store.get_command(id.as_str())? else {
            return Ok(());
        };
        let bus = self.event_buses.lock().await.get(id.as_str()).cloned();
        if let Some(bus) = bus.filter(|bus| bus.handed_over()) {
            bus.sender().recovered_terminal(
                self.paths
                    .read_command_events(&command.session_id, &command.id),
            );
            self.retire_event_bus(id.as_str());
        }
        if let Some(result) = command.result.as_deref().and_then(read_command_result) {
            crate::command::automation::controller::global().command_finalized(id, &result);
        }
        self.engines.ephemeral_secrets.remove(id);
        InlineWorkItemStore::new(self.paths.clone()).remove(&command.session_id, &command.id);
        Ok(())
    }
}

fn lost_record(what: &str) -> CommandError {
    CommandError::Other(format!(
        "{what} of a command whose push is due could not be used"
    ))
}

/// The same failure without the text of Git: the secrets that would have to
/// be removed from it are not known after a restart.
fn safe_failure(error: PushBackError) -> PushBackError {
    let message = match error.code() {
        failure_codes::PUSH_UNREACHABLE => "origin did not answer when awman pushed the command's work after a restart",
        failure_codes::GIT_AUTH_FAILED => "origin refused the credential when awman pushed the command's work after a restart",
        failure_codes::CREDENTIALS_LOST => return error,
        failure_codes::CANCELLED => "push cancelled",
        _ => "awman could not push the command's work after a restart: origin refused it, or the clone could not be prepared",
    };
    error.with_message(message)
}
