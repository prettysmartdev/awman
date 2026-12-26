//! The ordinary stdio agent lifecycle, shared by prompted sessions and setup
//! audits. Callers prepare policy, credentials and I/O; this owns the execution
//! until its final output has drained and the frontend releases the terminal.

use std::{future::Future, pin::Pin, sync::Arc};

use super::{AgentExecution, AgentExitInfo, AgentFrontend, AgentInstance, AgentRuntimeEngine};
use crate::data::command_status::CANCELLED_EXIT_CODE;
use crate::engine::error::EngineError;

pub trait SessionFrontend: Send {
    fn started(&mut self, execution: &AgentExecution);
    fn cancelled(&mut self) {}
    /// Stopping a cancelled agent failed; the user is told, not only the log.
    fn stop_failed(&mut self, error: &EngineError);
    fn drain_output(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    fn finished(&mut self, exit_code: i32);
}

pub struct SessionOutcome {
    pub exit: Result<AgentExitInfo, EngineError>,
    pub cancelled: bool,
}

/// A returned error means launch failed; an outcome means an agent ran, even
/// when waiting failed. Cancellation stops the runtime resource and reaps the
/// execution before releasing its output and terminal.
pub async fn run(
    instance: Box<dyn AgentInstance>,
    runtime: Arc<dyn AgentRuntimeEngine>,
    io: Box<dyn AgentFrontend>,
    cancel: impl Future<Output = ()> + Send,
    frontend: &mut dyn SessionFrontend,
) -> Result<SessionOutcome, EngineError> {
    let mut execution = match instance.run_with_frontend(io) {
        Ok(execution) => execution,
        Err(error) => {
            frontend.drain_output().await;
            frontend.finished(1);
            return Err(error);
        }
    };
    frontend.started(&execution);
    let handle = execution.handle().clone();
    let cancel_handle = execution.cancel_handle();
    let wait = execution.wait();
    tokio::pin!(wait);
    let (exit, cancelled) = tokio::select! {
        // Poll wait first to arm backend cancellation ownership, including
        // when cancellation arrived during launch. Completed exits win races.
        biased;
        exit = &mut wait => (exit, false),
        _ = cancel => {
            frontend.cancelled();
            // Keep polling wait while the blocking runtime stop runs. A
            // failed stop is shown at once: the wait may then never end.
            let stop = async {
                if let Err(error) =
                    stop_cancelled_agent(runtime, handle, cancel_handle, None).await
                {
                    frontend.stop_failed(&error);
                }
            };
            let (exit, ()) = tokio::join!(&mut wait, stop);
            (exit, true)
        }
    };
    frontend.drain_output().await;
    frontend.finished(session_exit_code(&exit, cancelled));
    Ok(SessionOutcome { exit, cancelled })
}

/// The one exit code rule for an agent session: a nonzero exit is reported
/// as it is; a clean exit or a failed wait of a cancelled run is
/// [`CANCELLED_EXIT_CODE`]; a failed wait otherwise is 1.
pub fn session_exit_code(exit: &Result<AgentExitInfo, EngineError>, cancelled: bool) -> i32 {
    session_exit_code_of(exit.as_ref().ok().map(|exit| exit.exit_code), cancelled)
}

/// [`session_exit_code`] over the provider's exit code alone (`None` when
/// waiting for it failed), for a caller that has already reduced the wait.
pub fn session_exit_code_of(exit_code: Option<i32>, cancelled: bool) -> i32 {
    match exit_code {
        Some(code) if code != 0 => code,
        _ if cancelled => CANCELLED_EXIT_CODE,
        Some(code) => code,
        None => 1,
    }
}

/// Stop an agent being cancelled: its graceful interrupt, then stop and
/// remove its runtime resource. Runs off the async executor, so a hung
/// runtime CLI never blocks it. With a `deadline` (automation's saved
/// cancellation budget) it stops waiting there. Every cancellation path uses
/// this one sequence; the caller shows a returned error to the user.
pub async fn stop_cancelled_agent(
    runtime: Arc<dyn AgentRuntimeEngine>,
    handle: super::AgentHandle,
    interrupt: Option<super::execution::CancelHandle>,
    deadline: Option<tokio::time::Instant>,
) -> Result<(), EngineError> {
    let stop = tokio::task::spawn_blocking(move || match interrupt {
        // Docker and Apple: the interrupt is the whole stop-then-remove, so
        // the container is not stopped a second time once it is gone.
        Some(interrupt) if interrupt.stops_agent() => interrupt.cancel(),
        interrupt => {
            if let Some(interrupt) = interrupt {
                // A failed interrupt is followed by the hard stop below.
                let _ = interrupt.cancel();
            }
            // A resource that is still present after a failed removal is a
            // failed cleanup the user must see, not a silent success.
            runtime.stop(&handle)?;
            remove_stopped_agent(runtime.as_ref(), &handle.id)
        }
    });
    let joined = match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, stop).await {
            Ok(joined) => joined,
            Err(_) => {
                return Err(EngineError::Other(
                    "stopping the agent did not finish before the cancellation deadline".into(),
                ))
            }
        },
        None => stop.await,
    };
    joined.map_err(|e| EngineError::Other(format!("the stop task failed: {e}")))?
}

/// Some runtimes remove on stop or do not support explicit removal. A failed
/// removal is only an error when the resource still exists (or cannot be read).
pub(crate) fn remove_stopped_agent(
    runtime: &dyn AgentRuntimeEngine,
    id: &str,
) -> Result<(), EngineError> {
    match runtime.remove_agent(id) {
        Ok(()) | Err(EngineError::UnsupportedOnRuntime { .. }) => Ok(()),
        Err(error) => {
            let still_present = runtime
                .list_running_all()
                .and_then(|mut running| {
                    running.extend(runtime.list_stopped()?);
                    Ok(running)
                })
                .map(|agents| agents.iter().any(|h| h.id == id))
                .unwrap_or(true);
            if still_present {
                Err(error)
            } else {
                Ok(())
            }
        }
    }
}

/// Stop then best-effort remove, returning whether removal succeeded. Shared
/// with `agents kill` so cancellation has the same runtime cleanup semantics.
pub fn stop_and_remove_agent(
    runtime: &dyn AgentRuntimeEngine,
    handle: &super::AgentHandle,
) -> Result<bool, EngineError> {
    runtime.stop(handle)?;
    Ok(remove_stopped_agent(runtime, &handle.id).is_ok())
}
