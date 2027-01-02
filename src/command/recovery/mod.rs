//! The one recovery of commands that awman left running, and of containers
//! that it could not confirm gone.
//!
//! [`RestartRecovery::recover`] runs at every start: of the daemon, and of its
//! worker, for pushed and for pulled commands. It reads and writes only the
//! database and the data folder. The containers are left to
//! [`ContainerCleanups`], which runs as long as the daemon, so a runtime that
//! hangs or is not there never keeps the daemon from starting.
pub mod cleanups;
mod outcome;

use std::sync::Arc;

pub use cleanups::{CleanupParts, ContainerCleanups, UnfinishedWork};
pub(crate) use outcome::PULLED;

use crate::command::{
    commands::api_server::{
        cancel::TokenRegistry,
        inline_work_item::InlineWorkItemStore,
        queue_worker::{
            finalize_completed_from_sidecars, finalize_unowned_command,
            recover_automation_executions, session_pushes, unless_database, RecoveryScope,
        },
    },
    dispatch::Engines,
};
use crate::data::{
    agent_failure,
    api_lifecycle_store::CommandLifecycleStore,
    command_cleanups::{CleanupReason, CommandCleanupStore},
    command_status::{CommandCompletion, CommandStatus, CANCELLED_EXIT_CODE},
    error::DataError,
    fs::{
        api_db::{
            failure_codes, failure_stages, CommandFailure, CommandListFilter, CommandRecord,
            CommandResult, SqliteSessionStore,
        },
        api_paths::ApiPaths,
    },
    ids::CommandId,
};
use cleanups::CommandOwners;
use outcome::RestartOutcome;

pub struct RestartRecovery {
    store: Arc<SqliteSessionStore>,
    lifecycle: CommandLifecycleStore,
    paths: ApiPaths,
    engines: Engines,
    cancels: Arc<TokenRegistry>,
    cleanups: CommandCleanupStore,
    owners: CommandOwners,
}

impl RestartRecovery {
    pub fn new(
        store: Arc<SqliteSessionStore>,
        lifecycle: CommandLifecycleStore,
        paths: ApiPaths,
        engines: Engines,
        cancels: Arc<TokenRegistry>,
    ) -> Result<Self, DataError> {
        Ok(Self {
            cleanups: CommandCleanupStore::new(store.clone()),
            owners: CommandOwners::new(store.clone(), &paths, cancels.clone())?,
            store,
            lifecycle,
            paths,
            engines,
            cancels,
        })
    }

    /// End or requeue every command whose owner is gone. Its containers are
    /// recorded first: whatever happens in between, nothing starts in its
    /// session before they are confirmed gone. An error is one of the
    /// database; what is wrong with a single command only ends that command.
    pub fn recover(&self) -> Result<(), DataError> {
        let interrupted = self.interrupted()?;
        for command in &interrupted {
            // Its push is being finished, maybe right now.
            if self.store.is_push_deferred(&id_of(command))? {
                continue;
            }
            // A worker that failed can have left the command's code running.
            self.cancels.cancel(&command.id);
            self.cancels.unregister(&command.id);
        }
        let mut held = interrupted.iter().map(id_of).collect::<Vec<_>>();
        held.extend(self.unfinished_teardowns()?);
        for cleanup in self.cleanups.list()? {
            held.push(cleanup.command_id);
        }
        self.cleanups.insert_all(&held, CleanupReason::Restart)?;

        // What a command recorded about its own end is never rewritten.
        let unknown = finalize_completed_from_sidecars(&self.store, &self.paths)?;
        let scope = RecoveryScope {
            damaged: &unknown,
            ..Default::default()
        };
        recover_automation_executions(&self.store, &self.paths, &scope)?;
        for command in &interrupted {
            let ended = unknown.iter().any(|id| id.as_str() == command.id);
            // One that can't be ended is not started again either.
            unless_database(self.settle(&command.id, ended), &id_of(command))?;
        }
        for id in self
            .lifecycle
            .cancel_marked_queued(&awman_time::Utc::now().to_rfc3339())?
            .iter()
            .chain(&held)
        {
            if let Err(error) = finalize_unowned_command(&self.store, &self.paths, id.as_str()) {
                tracing::error!(command_id = %id, %error, "Failed to publish the end of a command");
            }
        }
        Ok(())
    }

    fn interrupted(&self) -> Result<Vec<CommandRecord>, DataError> {
        let mut interrupted = Vec::new();
        for command in self.list(CommandStatus::Running)? {
            if self.owners.is_left_behind(&command)? {
                interrupted.push(command);
            }
        }
        Ok(interrupted)
    }

    /// Cancelled commands that still owe their teardown.
    fn unfinished_teardowns(&self) -> Result<Vec<CommandId>, DataError> {
        let cancelled = self.list(CommandStatus::Cancelled)?;
        Ok(cancelled
            .iter()
            .filter(|command| {
                !matches!(
                    self.paths
                        .read_command_cleanup(&command.session_id, &command.id),
                    Ok(None)
                )
            })
            .map(id_of)
            .collect())
    }

    fn list(&self, status: CommandStatus) -> Result<Vec<CommandRecord>, DataError> {
        self.store.list_commands_filtered(&CommandListFilter {
            session_id: None,
            status: Some(status),
            labels: &[],
            limit: i64::MAX,
        })
    }

    /// `may_have_ended`: its recorded completion was of no use.
    fn settle(&self, id: &str, may_have_ended: bool) -> Result<(), DataError> {
        let Some(command) = self.store.get_command(id)? else {
            return Ok(());
        };
        // `ContainerCleanups` ends a command whose push is still due.
        if command.status != CommandStatus::Running
            || self.store.is_push_deferred(&id_of(&command))?
        {
            return Ok(());
        }
        let request = self.lifecycle.cancel_request(&id_of(&command))?;
        let outcome = match RestartOutcome::of(&command, request.is_some()) {
            RestartOutcome::Requeued if may_have_ended => RestartOutcome::Lost,
            outcome => outcome,
        };
        let changed = match outcome {
            RestartOutcome::Cancelled => self.lifecycle.cancel_if_running(
                &id_of(&command),
                &awman_time::Utc::now().to_rfc3339(),
                &request.expect("a requested cancel is recorded"),
            )?,
            RestartOutcome::Ended => self.end(
                &command,
                CommandStatus::Cancelled,
                CANCELLED_EXIT_CODE,
                failure_codes::DAEMON_RESTARTED,
                "awman stopped while this command ran; the owner of its lease can send a new one",
            )?,
            RestartOutcome::Lost => self.end(
                &command,
                CommandStatus::Error,
                1,
                agent_failure::EXECUTION_LOST,
                "awman stopped while this command ran, and it was not started again",
            )?,
            RestartOutcome::Requeued => self.store.requeue_interrupted(&command)?,
        };
        if changed {
            tracing::info!(
                command_id = id,
                ?outcome,
                "Recovered an interrupted command"
            );
        } else {
            // Its cleanup row still holds the session.
            tracing::error!(
                command_id = id,
                ?outcome,
                "An interrupted command changed during its recovery"
            );
        }
        Ok(())
    }

    fn end(
        &self,
        command: &CommandRecord,
        status: CommandStatus,
        exit_code: i32,
        code: &str,
        message: &str,
    ) -> Result<bool, DataError> {
        let outputs = self
            .paths
            .command_output_dir(&command.session_id, &command.id);
        let result = CommandResult {
            outcome: status.terminal_wire_kind(),
            exit_code: Some(exit_code),
            error: Some(message.into()),
            failure: Some(CommandFailure {
                stage: failure_stages::STEP.into(),
                code: code.into(),
                message: message.into(),
                step: None,
                details: None,
            }),
            outputs: Some(crate::data::fs::command_outputs::summarize_output_dir(
                &outputs,
            )),
            pushed: session_pushes(&self.store, &command.session_id)?.then_some(None),
            ..Default::default()
        };
        let ended = self.store.finalize_running_command(
            &command.id,
            &CommandCompletion {
                attempt: command.attempt,
                status,
                exit_code,
                result_json: serde_json::to_string(&result).expect("typed command result"),
                finished_at: awman_time::Utc::now().to_rfc3339(),
            },
        )?;
        if ended {
            self.engines.ephemeral_secrets.remove(&id_of(command));
            InlineWorkItemStore::new(self.paths.clone()).remove(&command.session_id, &command.id);
            // Only a command that was asked to cancel owes its teardown.
            if let Err(error) = self
                .paths
                .remove_command_cleanup(&command.session_id, &command.id)
            {
                tracing::warn!(command_id = %command.id, %error, "Failed to retire command cleanup recipe");
            }
        }
        Ok(ended)
    }
}

fn id_of(command: &CommandRecord) -> CommandId {
    CommandId::parse(&command.id).expect("persisted command id")
}
