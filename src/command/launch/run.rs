//! Stage 4: run one transport. Stdio goes through the shared
//! `agent_runtime::session::run`; ACP and native automation keep their own
//! protocols. Stdio and both automation routes take the agent's terminal I/O
//! through `begin_agent_session` and release it through
//! `finish_agent_session` after the output drained, on every path including
//! launch errors. ACP takes no terminal: its updates, permission requests and
//! diagnostics go through the frontend's `AcpFrontend`. Every route stops a
//! cancelled agent with `session::stop_cancelled_agent` and shows a failed
//! stop to the user.

use std::future::Future;
use std::pin::Pin;

use tokio_util::sync::CancellationToken;

use super::admit::{Admitted, Transport};
use super::tail::LaunchTail;
use super::{SessionLaunch, SessionLaunchFrontend, SessionLaunchOutcome, Started};
use crate::command::automation::launch::{
    stop_by_deadline, wait_dropped, HeadlessRun, StartRequest,
};
use crate::command::commands::agent_setup::{cancelled_message, stop_failed_message};
use crate::command::commands::launch_policy::LaunchPolicy;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::settings_profile::NativeSessionId;
use crate::engine::agent_runtime::session::{session_exit_code, stop_cancelled_agent};
use crate::engine::agent_runtime::AgentExitInfo;
use crate::engine::container::options::{AutoMode, YoloMode};
use crate::engine::error::EngineError;

type Exit = Result<AgentExitInfo, EngineError>;

/// The exit and whether the run was cancelled.
struct Ran {
    exit: Exit,
    cancelled: bool,
}

pub(crate) async fn run(
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &Admitted,
    started: Started,
    tail: &mut LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<SessionLaunchOutcome, CommandError> {
    // The last start boundary, shared by every transport: a cancel queued
    // after the build starts nothing (no terminal, ACP session, automation
    // record or process), and unused worktrees stay unused.
    let started = Started {
        instance: super::start_or_cancel(started.instance, cancel, &intent.label(), frontend)
            .await?,
        ..started
    };
    tail.launch_attempted()?;
    let route = Route {
        engines,
        intent,
        admitted,
        cancel,
    };
    let ran = match admitted.transport {
        Transport::Stdio => stdio(&route, started, tail, frontend).await?,
        Transport::Acp => acp(&route, started, tail, frontend).await?,
        Transport::InteractiveAutomation(mode) => {
            interactive_automation(&route, started, mode, tail, frontend).await?
        }
        Transport::HeadlessAutomation(mode) => {
            let io = frontend.begin_agent_session();
            let ran = headless_automation(&route, started, mode, io, tail, frontend).await;
            frontend.wait_output_drained().await;
            frontend.finish_agent_session(ran.as_ref().map_or(1, Ran::code));
            ran?
        }
    };
    LaunchPolicy::report_session_end(frontend, &intent.label(), &ran.exit);
    if let Some(finished) = &tail.automation_finished {
        crate::command::automation::launch::into_command_result(finished)?;
    }
    // A failed wait is never an absent, successful exit.
    let exit_code = ran.code();
    ran.exit.map_err(CommandError::RuntimeWaitFailed)?;
    Ok(SessionLaunchOutcome {
        automation: tail
            .automation_finished
            .as_ref()
            .map(|f| f.automation.clone()),
        automation_final_message: tail
            .automation_finished
            .as_ref()
            .and_then(|f| f.final_message.clone()),
        agent: admitted.agent.as_str().to_string(),
        exit_code,
    })
}

impl Ran {
    /// The launch's exit code, which a frontend's session window also
    /// reports when released: a provider's nonzero exit as it is, otherwise
    /// cancellation, otherwise the exit.
    fn code(&self) -> i32 {
        session_exit_code(&self.exit, self.cancelled)
    }
}

/// What every transport route reads.
struct Route<'a> {
    engines: &'a Engines,
    intent: &'a SessionLaunch,
    admitted: &'a Admitted,
    cancel: &'a CancellationToken,
}

/// The automation controller's start request. Automation admission requires a
/// settings profile, so a launch without one cannot reach here; it is still a
/// typed refusal rather than a panic.
fn start_request<'a>(
    route: &Route<'a>,
    started: &'a Started,
    tail: &'a LaunchTail,
    mode: crate::data::automation::AutomationMode,
    host: Result<crate::command::automation::launch::AutomationHosting, CommandError>,
    interactive: bool,
) -> Result<StartRequest<'a>, CommandError> {
    let profile = tail.profile().ok_or_else(|| {
        CommandError::InvalidRequest("native automation requires a settings profile".into())
    })?;
    Ok(StartRequest {
        command: route.intent.command,
        session: &started.session,
        definition: &route.admitted.definition,
        profile,
        policy: &route.admitted.policy.policy,
        mode,
        requested_native: route.intent.flags.profile.agent_session.clone(),
        runtime: route.engines.runtime.runtime_name().to_string(),
        host,
        // The guarded first turn leads with the project context of a
        // definition that has no system-prompt delivery.
        initial_task: interactive
            .then(|| match &started.first_prompt_context {
                Some(context) => Some(crate::engine::agent::definition::with_project_context(
                    context,
                    route.intent.task.as_deref(),
                )),
                None => route.intent.task.clone(),
            })
            .flatten(),
        interactive,
        channel: interactive
            .then(|| started.run_opts.automation_channel.clone())
            .flatten(),
    })
}

/// Drive `run` to its end, and `record` the native session identity the
/// moment it is seen. A failed record is logged here: the tail records the
/// identity again when the run ends, and reports the failure then.
async fn recording_identity<T>(
    run: impl Future<Output = T>,
    identified: impl Future<Output = NativeSessionId>,
    record: impl FnOnce(&NativeSessionId) -> Result<(), CommandError>,
) -> T {
    tokio::pin!(run);
    tokio::select! {
        biased;
        id = identified => {
            if let Err(error) = record(&id) {
                tracing::warn!(%error, "the native session identity is not stored yet");
            }
        }
        ended = &mut run => return ended,
    }
    run.await
}

/// The ordinary stdio session: the shared runner owns launch, wait,
/// cancellation (stop and reap) and the I/O release.
async fn stdio(
    route: &Route<'_>,
    started: Started,
    tail: &mut LaunchTail,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
    let Route {
        engines,
        intent,
        admitted,
        cancel,
    } = *route;
    let io = frontend.begin_agent_session();
    let io = tail.observe_native_output(io, &started.run_opts, &admitted.definition);
    let mismatch = tail.native_stream.mismatch.clone();
    let launched = tail.launch_marker();
    let label = intent.label();
    let mut presenter = crate::command::commands::agent_setup::LaunchSessionFrontend {
        frontend,
        label: &label,
        on_started: || launched.mark(),
    };
    let session = crate::engine::agent_runtime::session::run(
        started.instance,
        engines.runtime.clone(),
        io,
        async {
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = mismatch.cancelled() => {},
            }
        },
        &mut presenter,
    );
    let identified = tail.native_stream.identified();
    let outcome = recording_identity(session, identified, |id| tail.observe_identity(id)).await?;
    Ok(Ran {
        exit: outcome.exit,
        cancelled: outcome.cancelled,
    })
}

/// ACP: the handshake and every turn race cancellation; the task (if any)
/// is the first turn. Diagnostics reach the frontend on every path.
async fn acp(
    route: &Route<'_>,
    started: Started,
    tail: &mut LaunchTail,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
    let Route {
        engines,
        intent,
        admitted,
        cancel,
    } = *route;
    let (runtime_frontend, transport) = crate::engine::acp::AcpTransport::channel();
    let execution = started
        .instance
        .run_with_frontend(Box::new(runtime_frontend))?;
    // ACP owns its protocol I/O, but the launch still reports to the same window.
    frontend.set_stuck_sender(execution.stuck_sender());
    tail.launch_marker().mark();
    let handle = execution.handle().clone();
    // Layer 2 owns the flags, so it turns them into the permission policy.
    let permissions = if matches!(started.run_opts.yolo, Some(YoloMode::Enabled))
        || matches!(started.run_opts.auto, Some(AutoMode::Enabled))
    {
        crate::engine::acp::PermissionPolicy::AutoApprove
    } else {
        crate::engine::acp::PermissionPolicy::Ask
    };
    let mut session =
        crate::engine::acp::AcpSession::from_transport(execution, transport, permissions)
            .with_agent_name(admitted.agent.as_str())
            .with_first_prompt_context(started.first_prompt_context.clone());
    let crate::command::project::agent_launch::AcpPaths { cwd, dirs } = &started.acp;
    let driven = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        driven = async {
            session
                .initialize_with_dirs(cwd, dirs, admitted.policy.acp_mode_id.as_deref())
                .await?;
            Ok::<_, EngineError>(
                session.drive_with_initial_prompt(&mut *frontend, intent.task.clone()).await,
            )
        } => Some(driven),
    };
    let ran = match driven {
        Some(Ok(exit)) => Ran {
            exit,
            cancelled: false,
        },
        Some(Err(error)) => {
            // A failed handshake: reap the container, report what it said.
            if let Err(reap) = session.shutdown().await {
                frontend.write_message(stop_failed_message(&intent.label(), &reap));
            }
            report_diagnostics(&mut session, frontend);
            return Err(error.into());
        }
        None => {
            frontend.write_message(cancelled_message(&intent.label()));
            if let Err(error) =
                stop_cancelled_agent(engines.runtime.clone(), handle, None, None).await
            {
                frontend.write_message(stop_failed_message(&intent.label(), &error));
            }
            Ran {
                exit: session.shutdown().await,
                cancelled: true,
            }
        }
    };
    report_diagnostics(&mut session, frontend);
    Ok(ran)
}

fn report_diagnostics(
    session: &mut crate::engine::acp::AcpSession,
    frontend: &mut dyn SessionLaunchFrontend,
) {
    for message in session.take_diagnostics() {
        frontend.write_message(message);
    }
}

/// Interactive native automation: the task is delivered once, guarded,
/// after readiness, through the execution-private lifecycle channel.
async fn interactive_automation(
    route: &Route<'_>,
    started: Started,
    mode: crate::data::automation::AutomationMode,
    tail: &mut LaunchTail,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
    let Route {
        engines, cancel, ..
    } = *route;
    let cancel_timeout = started
        .session
        .effective_config()
        .automation_timeouts()?
        .cancel
        .to_duration();
    let host = frontend.automation_host();
    let run = crate::command::automation::launch::start(start_request(
        route, &started, tail, mode, host, true,
    )?)?;
    let io = frontend.begin_agent_session();
    let launched = tail.launch_marker();
    let identified = run.owned.identified();
    let interactive = crate::command::automation::launch::run_interactive(
        run,
        started.instance,
        io,
        engines.runtime.clone(),
        cancel.clone(),
        cancel_timeout,
        |execution| {
            launched.mark();
            frontend.set_stuck_sender(execution.stuck_sender());
        },
    );
    let end = recording_identity(interactive, identified, |id| tail.observe_identity(id)).await;
    let label = route.intent.label();
    if end.finished.cancelled {
        frontend.write_message(cancelled_message(&label));
    }
    if let Some(error) = &end.stop_failed {
        frontend.write_message(stop_failed_message(&label, error));
    }
    let ran = Ran {
        exit: end.exit,
        cancelled: end.finished.cancelled,
    };
    tail.automation_finished = Some(end.finished);
    frontend.wait_output_drained().await;
    frontend.finish_agent_session(ran.code());
    Ok(ran)
}

/// Headless native automation: one durable turn reserved before the
/// provider's one-shot runs. The saved startup deadline replaces the
/// first-byte grace, and an accepted stop is bounded by the saved
/// cancellation budget. The caller owns the I/O release.
async fn headless_automation(
    route: &Route<'_>,
    started: Started,
    mode: crate::data::automation::AutomationMode,
    io: Box<dyn crate::engine::agent_runtime::AgentFrontend>,
    tail: &mut LaunchTail,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
    let Route {
        engines,
        intent,
        admitted,
        cancel,
    } = *route;
    let task = intent
        .task
        .clone()
        .ok_or_else(|| CommandError::InvalidRequest("headless automation needs a task".into()))?;
    let io = tail.observe_native_output(io, &started.run_opts, &admitted.definition);
    let host = frontend.automation_host();
    let mut run = HeadlessRun::start(
        start_request(route, &started, tail, mode, host, false)?,
        &task,
    )?;
    run.launching()?;
    let io = crate::command::automation::frontend::with_lifecycle_deadline(io);
    let mut execution = match started.instance.run_with_frontend(io) {
        Ok(execution) => execution,
        Err(error) => {
            // The spawn failed: the reserved turn ends failed, never replayed.
            let failed: Exit = Err(EngineError::Other(error.to_string()));
            let finished = run.finish(&tail.native_stream, &failed, false).await;
            let storage = crate::command::automation::launch::into_command_result(&finished).err();
            tail.automation_finished = Some(finished);
            return Err(match storage {
                Some(error @ CommandError::Data(_)) => error,
                _ => error.into(),
            });
        }
    };
    tail.launch_marker().mark();
    let mut running_error = run.running().err();
    frontend.set_stuck_sender(execution.stuck_sender());
    let handle = execution.handle().clone();
    let mut cancel_handle = execution.cancel_handle();
    let (wait_tx, mut wait_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = wait_tx.send(execution.wait().await);
    });
    let startup_expiry: Pin<Box<dyn Future<Output = ()> + Send>> =
        Box::pin(run.startup_expiry(&tail.native_stream));
    let cancel_budget = run.cancel_timeout();
    let mismatch = tail.native_stream.mismatch.clone();
    enum Interrupt {
        Cancel,
        Startup,
        Storage,
    }
    tokio::pin!(startup_expiry);
    let identified = tail.native_stream.identified();
    tokio::pin!(identified);
    let mut identity_stored = false;
    let first = loop {
        if running_error.is_some() {
            break Err(Interrupt::Storage);
        }
        tokio::select! {
            biased;
            // Stored and announced while the provider runs: a crash after
            // this point still ends with the conversation it can resume.
            id = &mut identified, if !identity_stored => {
                identity_stored = true;
                running_error = tail
                    .observe_identity(&id)
                    .and_then(|()| Ok(run.observe_identity(&id)?))
                    .err();
            }
            result = &mut wait_rx => break Ok(result.unwrap_or_else(|_| wait_dropped())),
            _ = async { tokio::select! { _ = cancel.cancelled() => {}, _ = mismatch.cancelled() => {} } } => break Err(Interrupt::Cancel),
            _ = &mut startup_expiry => break Err(Interrupt::Startup),
        }
    };
    let mut cancelled = false;
    let exit = match first {
        Ok(exit) => exit,
        Err(why) => {
            let warning = |text: String| UserMessage {
                level: MessageLevel::Warning,
                text,
            };
            frontend.write_message(match why {
                Interrupt::Storage => warning(format!(
                    "{}: storage failed; stopping the agent",
                    intent.label()
                )),
                Interrupt::Cancel => {
                    cancelled = true;
                    cancelled_message(&intent.label())
                }
                Interrupt::Startup => {
                    run.startup_expired();
                    warning(format!(
                        "{}: the agent did not start before the automation startup deadline; stopping it",
                        intent.label()
                    ))
                }
            });
            let stopped = stop_by_deadline(
                engines.runtime.clone(),
                handle,
                cancel_handle.take(),
                &mut wait_rx,
                tokio::time::Instant::now() + cancel_budget,
            )
            .await;
            if let Some(error) = &stopped.stop_failed {
                frontend.write_message(stop_failed_message(&intent.label(), error));
            }
            if stopped.cleanup_pending {
                // Published by the deadline; the cleanup obligation stays.
                run.cleanup_pending();
                tail.late_exit = Some(wait_rx);
            }
            stopped.exit
        }
    };
    tail.automation_finished = Some(run.finish(&tail.native_stream, &exit, cancelled).await);
    if let Some(error) = running_error {
        return Err(error);
    }
    Ok(Ran { exit, cancelled })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exit(code: i32) -> Exit {
        let now = awman_time::DateTime::from_timestamp(0, 0).unwrap();
        Ok(AgentExitInfo {
            exit_code: code,
            signal: None,
            started_at: now,
            ended_at: now,
        })
    }

    #[test]
    fn a_provider_failure_survives_cancellation_and_a_clean_cancel_is_130() {
        for cancelled in [true, false] {
            for code in [1, 17, 42, 130, 255] {
                let ran = Ran {
                    exit: exit(code),
                    cancelled,
                };
                assert_eq!(ran.code(), code);
            }
        }
        let cancelled = Ran {
            exit: exit(0),
            cancelled: true,
        };
        assert_eq!(cancelled.code(), 130);
        let clean = Ran {
            exit: exit(0),
            cancelled: false,
        };
        assert_eq!(clean.code(), 0);
    }

    #[test]
    fn a_failed_wait_is_a_failed_command_that_keeps_its_engine_error() {
        for cancelled in [true, false] {
            let ran = Ran {
                exit: Err(EngineError::Container(
                    "synthetic runtime wait failure".into(),
                )),
                cancelled,
            };
            assert_ne!(ran.code(), 0);
            let error = ran
                .exit
                .map_err(CommandError::RuntimeWaitFailed)
                .unwrap_err();
            assert_eq!(
                (error.exit_code(), error.http_status(), error.code()),
                (1, 500, crate::data::agent_failure::RUNTIME_WAIT_FAILED)
            );
            assert!(error.to_string().contains("synthetic runtime wait failure"));
            assert!(matches!(
                std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<EngineError>()),
                Some(EngineError::Container(_))
            ));
        }
    }
}
