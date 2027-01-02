//! Cancelling an API command (WI 0135): the one owner of the cancel decision
//! table. Routes map a [`CancelOutcome`] to HTTP; they decide nothing.
//!
//! | Row when the request arrives | What happens                                   | Outcome            |
//! |------------------------------|------------------------------------------------|--------------------|
//! | none                         | nothing                                        | `NotFound`         |
//! | `done`/`error`/`cancelled`   | nothing                                        | `AlreadyTerminal`  |
//! | `queued`/`pending`           | row → `cancelled`; a `/v1/worker/runs` setup is told to stop | `Cancelled` |
//! | `running`                    | marker recorded, the owning worker's token fired | `Stopping`       |
//! | `running`, no owner          | (only between a crash and the next bootstrap) row → `cancelled` | `Cancelled` |
//! | `running`, no owner, sidecar | row → the recorded completion; an unreadable sidecar is an error | `AlreadyTerminal` |
//! | `running`, push still due    | marker recorded; the recovery of the push ends it | `Stopping`      |

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::command::error::CommandError;
use crate::data::api_lifecycle_store::CommandLifecycleStore;
use crate::data::command_cleanups::{CleanupReason, CommandCleanupStore};
use crate::data::command_status::{CancelReason, CancelRequest, CommandStatus};
use crate::data::fs::api_db::{CommandRecord, SqliteSessionStore};

/// In-process map from an id (command id, or session id for setups) to the
/// token the owning task observes. One instance per daemon for commands and
/// one for setups; both hang off `WorkerServices`.
#[derive(Default)]
pub struct TokenRegistry {
    tokens: Mutex<HashMap<String, CancellationToken>>,
    /// Commands whose own code runs in this process, even if the task that
    /// waited for it is gone: it can still launch a container.
    running: Mutex<HashMap<String, usize>>,
}

/// Held by a command's code while it runs.
pub struct RunningCommand {
    registry: Arc<TokenRegistry>,
    id: String,
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        let mut running = self.registry.lock_running();
        if let Some(count) = running.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.id);
            }
        }
    }
}

impl TokenRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.tokens.lock().expect("token registry lock poisoned")
    }

    fn lock_running(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.running.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Note that the code of command `id` runs until the value is dropped.
    pub fn enter(self: &Arc<Self>, id: &str) -> RunningCommand {
        *self.lock_running().entry(id.to_string()).or_default() += 1;
        RunningCommand {
            registry: self.clone(),
            id: id.to_string(),
        }
    }

    /// Whether something in this process owns command `id` or still runs it.
    pub fn is_owned(&self, id: &str) -> bool {
        self.is_registered(id) || self.lock_running().contains_key(id)
    }

    /// Create (or return the existing) token for `id`.
    pub fn register(&self, id: &str) -> CancellationToken {
        self.lock().entry(id.to_string()).or_default().clone()
    }

    pub fn unregister(&self, id: &str) {
        self.lock().remove(id);
    }

    /// Fire the token for `id`. `false` when nothing is registered.
    pub fn cancel(&self, id: &str) -> bool {
        match self.lock().get(id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    pub fn cancel_all(&self) -> Vec<String> {
        let tokens = self.lock();
        tokens
            .iter()
            .map(|(id, token)| {
                token.cancel();
                id.clone()
            })
            .collect()
    }
    pub fn is_registered(&self, id: &str) -> bool {
        self.lock().contains_key(id)
    }

    /// Run `claim` and register a token for what it claimed under one lock,
    /// so [`TokenRegistry::cancel_or`] never sees a claimed command that has
    /// no token yet. The queue worker claims through this.
    pub fn claim<T, E>(
        &self,
        claim: impl FnOnce() -> Result<Option<T>, E>,
        id_of: impl FnOnce(&T) -> String,
    ) -> Result<Option<(T, CancellationToken)>, E> {
        let mut tokens = self.lock();
        let Some(claimed) = claim()? else {
            return Ok(None);
        };
        let token = tokens.entry(id_of(&claimed)).or_default().clone();
        Ok(Some((claimed, token)))
    }

    /// Fire the token for `id` and return `true`; when none is registered,
    /// run `unowned` while still holding the lock (so no claim can register
    /// in between) and return `false`.
    pub fn cancel_or<E>(
        &self,
        id: &str,
        unowned: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let tokens = self.lock();
        match tokens.get(id) {
            Some(token) => {
                token.cancel();
                Ok(true)
            }
            None => {
                unowned()?;
                Ok(false)
            }
        }
    }
}

/// What a cancel request did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    NotFound,
    /// Already `done`/`error`/`cancelled`; carries the row so the route renders it.
    AlreadyTerminal(CommandRecord),
    /// Was queued (or running with no owner); is `cancelled` now. Carries the
    /// updated row.
    Cancelled(CommandRecord),
    /// Was running; the owning worker has been told to stop. The row stays
    /// `running` until the worker finalises it.
    Stopping {
        command_id: String,
        session_id: String,
        requested_at: String,
    },
}

/// The one owner of the cancel decision table. Routes map outcomes to HTTP.
#[derive(Clone)]
pub struct CommandCanceller {
    store: Arc<SqliteSessionStore>,
    lifecycle: CommandLifecycleStore,
    commands: Arc<TokenRegistry>,
    setups: Arc<TokenRegistry>,
    completion_paths: Option<crate::data::fs::api_paths::ApiPaths>,
}

impl CommandCanceller {
    pub fn new(
        store: Arc<SqliteSessionStore>,
        lifecycle: CommandLifecycleStore,
        commands: Arc<TokenRegistry>,
        setups: Arc<TokenRegistry>,
    ) -> Self {
        Self {
            store,
            lifecycle,
            commands,
            setups,
            completion_paths: None,
        }
    }

    pub fn with_completion_paths(mut self, paths: crate::data::fs::api_paths::ApiPaths) -> Self {
        self.completion_paths = Some(paths);
        self
    }

    fn finalize_unowned(&self, command_id: &str) -> Result<(), CommandError> {
        if let Some(paths) = &self.completion_paths {
            super::queue_worker::finalize_unowned_command(&self.store, paths, command_id)?;
        }
        Ok(())
    }

    /// A worker that could not store its completion has already published it;
    /// that outcome stands, whatever a later cancel asks for.
    fn finalize_from_sidecar(&self, command_id: &str) -> Result<bool, CommandError> {
        let Some(paths) = &self.completion_paths else {
            return Ok(false);
        };
        let Some(record) = self.store.get_command(command_id)? else {
            return Ok(false);
        };
        if record.status != CommandStatus::Running {
            return Ok(false);
        }
        Ok(super::queue_worker::finalize_running_from_sidecar(
            &self.store,
            paths,
            &record,
        )?)
    }

    pub fn cancel(&self, command_id: &str) -> Result<CancelOutcome, CommandError> {
        let Some(record) = self.store.get_command(command_id)? else {
            return Ok(CancelOutcome::NotFound);
        };
        if record.status.is_terminal() {
            return Ok(CancelOutcome::AlreadyTerminal(record));
        }

        let now = awman_time::Utc::now().to_rfc3339();
        if record.status.is_claimable()
            && self.lifecycle.cancel_if_queued(
                &crate::data::ids::CommandId::parse(command_id)
                    .expect("validated persisted resource id"),
                &now,
            )?
        {
            // A `/v1/worker/runs` command waits in the queue while its session is
            // set up: abandon that setup too.
            if let Some(run) = self.lifecycle.run_for_command(
                &crate::data::ids::CommandId::parse(command_id)
                    .expect("validated persisted resource id"),
            )? {
                self.setups.cancel(run.session_id.as_str());
            }
            self.finalize_unowned(command_id)?;
            return Ok(CancelOutcome::Cancelled(self.reread(record)?));
        }

        // Running, or claimed by a worker since the read above.
        self.lifecycle.request_cancel(
            &crate::data::ids::CommandId::parse(command_id)
                .expect("validated persisted resource id"),
            &now,
        )?;
        let request = self
            .lifecycle
            .cancel_request(
                &crate::data::ids::CommandId::parse(command_id)
                    .expect("validated persisted resource id"),
            )?
            .unwrap_or(CancelRequest {
                requested_at: now.clone(),
                reason: CancelReason::Requested,
            });
        let owned = self.commands.cancel_or(command_id, || {
            let id = crate::data::ids::CommandId::parse(command_id).expect("validated command id");
            // Nobody stopped its containers, and once it has ended no
            // recovery looks for them.
            CommandCleanupStore::new(self.store.clone()).insert(&id, CleanupReason::Restart)?;
            // Whoever finishes its push reads the request, and ends it.
            if !self.store.is_push_deferred(&id)? && !self.finalize_from_sidecar(command_id)? {
                self.lifecycle.cancel_if_running(&id, &now, &request)?;
            }
            Ok::<(), CommandError>(())
        })?;
        if !owned {
            let current = self.reread(record.clone())?;
            match current.status {
                CommandStatus::Cancelled => {
                    self.finalize_unowned(command_id)?;
                    return Ok(CancelOutcome::Cancelled(self.reread(current)?));
                }
                s if s.is_terminal() => return Ok(CancelOutcome::AlreadyTerminal(current)),
                // Not finalised (the row left `running` some other way):
                // the marker is recorded, so restart recovery cancels it.
                _ => {}
            }
        }
        Ok(CancelOutcome::Stopping {
            command_id: record.id,
            session_id: record.session_id,
            requested_at: request.requested_at,
        })
    }

    /// The row as it is now, falling back to `record` if it vanished.
    fn reread(&self, record: CommandRecord) -> Result<CommandRecord, CommandError> {
        Ok(self.store.get_command(&record.id)?.unwrap_or(record))
    }
}
