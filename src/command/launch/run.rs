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

use super::admit::Admitted;
use super::tail::LaunchTail;
use super::{SessionLaunch, SessionLaunchFrontend, SessionLaunchOutcome, Started};
use crate::command::automation::launch::{HeadlessRun, StartRequest};
use crate::command::commands::agent_setup::stop_failed_message;
use crate::command::commands::launch_policy::{LaunchModeDecision, LaunchPolicy};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::command_status::CANCELLED_EXIT_CODE;
use crate::data::message::{MessageLevel, UserMessage};
use crate::engine::agent_runtime::session::stop_cancelled_agent;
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
    let route = Route {
        engines,
        intent,
        admitted,
        cancel,
    };
    let ran = match (intent.automation, admitted.withhold_task) {
        (Some(mode), true) => interactive_automation(&route, started, mode, tail, frontend).await?,
        _ if admitted.launch == LaunchModeDecision::Acp => {
            acp(&route, started, tail, frontend).await?
        }
        (None, _) => stdio(&route, started, tail, frontend).await?,
        (Some(mode), false) => {
            let io = frontend.begin_agent_session();
            let ran = headless_automation(&route, started, mode, io, tail, frontend).await;
            frontend.wait_output_drained().await;
            frontend.finish_agent_session(ran.as_ref().map_or(1, Ran::code));
            ran?
        }
    };
    LaunchPolicy::report_session_end(frontend, intent.label, &ran.exit);
    if let Some(finished) = &tail.automation_finished {
        crate::command::automation::launch::into_command_result(finished)?;
    }
    let exit_code = crate::command::dispatch::outcomes::agent_exit_code(ran.exit, ran.cancelled)?;
    Ok(SessionLaunchOutcome {
        automation: tail
            .automation_finished
            .as_ref()
            .map(|f| f.automation.clone()),
        automation_final_message: tail
            .automation_finished
            .as_ref()
            .and_then(|f| f.final_message.clone()),
        agent: Some(admitted.agent.as_str().to_string()),
        exit_code,
    })
}

impl Ran {
    /// The exit code a frontend's session window reports when released.
    fn code(&self) -> i32 {
        match (&self.exit, self.cancelled) {
            (_, true) => CANCELLED_EXIT_CODE,
            (Ok(exit), false) => exit.exit_code,
            (Err(_), false) => 1,
        }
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
        requested_native: route.intent.profile.agent_session.clone(),
        runtime: route.engines.runtime.runtime_name().to_string(),
        host,
        initial_task: interactive.then(|| route.intent.task.clone()).flatten(),
        interactive,
        channel: interactive
            .then(|| started.automation_channel.clone())
            .flatten(),
    })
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
    let mut io = frontend.begin_agent_session();
    if tail.has_profile() && started.run_opts.non_interactive {
        tail.observe_native = true;
        io = crate::engine::agent_output::native_observation::with_native_observation(
            io,
            admitted.definition.output_format,
            tail.native_stream.clone(),
        );
    }
    let mismatch = tail.native_stream.mismatch.clone();
    let launched = tail.launch_marker();
    let outcome = crate::engine::agent_runtime::session::run(
        started.instance,
        engines.runtime.clone(),
        io,
        async {
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = mismatch.cancelled() => {},
            }
        },
        &mut crate::command::commands::agent_setup::LaunchSessionFrontend {
            frontend,
            label: intent.label,
            on_started: || launched.mark(),
        },
    )
    .await?;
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
            .with_agent_name(admitted.agent.as_str());
    let (cwd, dirs) = &started.acp;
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
            let _ = session.shutdown().await;
            report_diagnostics(&mut session, frontend);
            return Err(error.into());
        }
        None => {
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!("{}: cancelled; stopping the agent", intent.label),
            });
            if let Err(error) =
                stop_cancelled_agent(engines.runtime.clone(), handle, None, None).await
            {
                frontend.write_message(stop_failed_message(intent.label, &error));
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
    let host = frontend.automation_host();
    let run = crate::command::automation::launch::start(start_request(
        route, &started, tail, mode, host, true,
    )?)?;
    let cancel_timeout = started
        .session
        .effective_config()
        .automation_timeouts()?
        .cancel
        .to_duration();
    let io = frontend.begin_agent_session();
    tail.launch_marker().mark();
    let (exit, finished) = crate::command::automation::launch::run_interactive(
        run,
        started.instance,
        io,
        engines.runtime.clone(),
        cancel.clone(),
        cancel_timeout,
    )
    .await;
    let ran = Ran {
        exit,
        cancelled: finished.cancelled,
    };
    tail.automation_finished = Some(finished);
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
    mut io: Box<dyn crate::engine::agent_runtime::AgentFrontend>,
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
    if tail.has_profile() && started.run_opts.non_interactive {
        tail.observe_native = true;
        io = crate::engine::agent_output::native_observation::with_native_observation(
            io,
            admitted.definition.output_format,
            tail.native_stream.clone(),
        );
    }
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
    let running_error = run.running().err();
    frontend.set_stuck_sender(execution.stuck_sender());
    let handle = execution.handle().clone();
    let mut cancel_handle = execution.cancel_handle();
    let (wait_tx, mut wait_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = wait_tx.send(execution.wait().await);
    });
    let dropped = || -> Exit {
        Err(EngineError::Other(
            "agent wait task dropped unexpectedly".into(),
        ))
    };
    let startup_expiry: Pin<Box<dyn Future<Output = ()> + Send>> =
        Box::pin(run.startup_expiry(&tail.native_stream));
    let cancel_budget = run.cancel_timeout();
    let mismatch = tail.native_stream.mismatch.clone();
    enum Interrupt {
        Cancel,
        Startup,
        Storage,
    }
    let first = if running_error.is_some() {
        Err(Interrupt::Storage)
    } else {
        tokio::select! {
            biased;
            result = &mut wait_rx => Ok(result.unwrap_or_else(|_| dropped())),
            _ = async { tokio::select! { _ = cancel.cancelled() => {}, _ = mismatch.cancelled() => {} } } => Err(Interrupt::Cancel),
            _ = startup_expiry => Err(Interrupt::Startup),
        }
    };
    let mut cancelled = false;
    let exit = match first {
        Ok(exit) => exit,
        Err(why) => {
            let text = match why {
                Interrupt::Storage => {
                    format!("{}: storage failed; stopping the agent", intent.label)
                }
                Interrupt::Cancel => {
                    cancelled = true;
                    format!("{}: cancelled; stopping the agent", intent.label)
                }
                Interrupt::Startup => {
                    run.startup_expired();
                    format!(
                        "{}: the agent did not start before the automation startup deadline; stopping it",
                        intent.label
                    )
                }
            };
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text,
            });
            // Bounded: a hung runtime cannot hold the saved deadline.
            let deadline = tokio::time::Instant::now() + cancel_budget;
            if let Err(error) = stop_cancelled_agent(
                engines.runtime.clone(),
                handle,
                cancel_handle.take(),
                Some(deadline),
            )
            .await
            {
                frontend.write_message(stop_failed_message(intent.label, &error));
            }
            match tokio::time::timeout_at(deadline, &mut wait_rx).await {
                Ok(result) => result.unwrap_or_else(|_| dropped()),
                Err(_) => {
                    // Publish by the deadline; the cleanup obligation stays.
                    run.cleanup_pending();
                    Err(EngineError::Other(
                        "the agent did not stop before the cancellation deadline".into(),
                    ))
                }
            }
        }
    };
    tail.automation_finished = Some(run.finish(&tail.native_stream, &exit, cancelled).await);
    if let Some(error) = running_error {
        return Err(error);
    }
    Ok(Ran { exit, cancelled })
}
