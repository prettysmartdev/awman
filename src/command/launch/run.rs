//! Stage 4: run one transport. Stdio goes through the shared
//! `agent_runtime::session::run`; ACP and native automation keep their own
//! protocols. Every route that takes the agent's I/O through
//! `begin_agent_session` releases it through `finish_agent_session` after
//! the output drained, on every path including launch errors.

use std::future::Future;
use std::pin::Pin;

use tokio_util::sync::CancellationToken;

use super::admit::Admitted;
use super::tail::LaunchTail;
use super::{SessionLaunch, SessionLaunchFrontend, SessionLaunchOutcome, Started};
use crate::command::automation::launch::{HeadlessRun, StartRequest};
use crate::command::commands::launch_policy::{LaunchModeDecision, LaunchPolicy};
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::data::command_status::CANCELLED_EXIT_CODE;
use crate::data::message::{MessageLevel, UserMessage};
use crate::engine::agent_runtime::session::stop_and_remove_agent;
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
    let ran = match (intent.automation, admitted.withhold_task) {
        (Some(mode), true) => {
            interactive_automation(
                engines, intent, admitted, started, mode, tail, cancel, frontend,
            )
            .await?
        }
        _ if admitted.launch == LaunchModeDecision::Acp => {
            acp(engines, intent, admitted, started, tail, cancel, frontend).await?
        }
        (None, _) => stdio(engines, intent, admitted, started, tail, cancel, frontend).await?,
        (Some(mode), false) => {
            let io = frontend.begin_agent_session();
            let ran = headless_automation(
                engines, intent, admitted, started, mode, io, tail, cancel, frontend,
            )
            .await;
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

#[allow(clippy::too_many_arguments)]
fn start_request<'a>(
    engines: &Engines,
    intent: &'a SessionLaunch,
    admitted: &'a Admitted,
    session: &'a crate::data::session::Session,
    tail: &'a LaunchTail,
    mode: crate::data::automation::AutomationMode,
    host: Result<crate::command::automation::launch::AutomationHosting, CommandError>,
    interactive: bool,
    channel: Option<crate::engine::agent::automation::observer::ChannelMount>,
) -> StartRequest<'a> {
    StartRequest {
        command: intent.command,
        session,
        definition: &admitted.definition,
        profile: tail
            .profile()
            .expect("automation admission requires a settings profile"),
        policy: &admitted.policy.policy,
        mode,
        requested_native: intent.profile.agent_session.clone(),
        runtime: engines.runtime.runtime_name().to_string(),
        host,
        initial_task: interactive.then(|| intent.task.clone()).flatten(),
        interactive,
        channel,
    }
}

/// The ordinary stdio session: the shared runner owns launch, wait,
/// cancellation (stop and reap) and the I/O release.
async fn stdio(
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &Admitted,
    started: Started,
    tail: &mut LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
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
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &Admitted,
    started: Started,
    tail: &mut LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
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
            let runtime = engines.runtime.clone();
            let stopped = tokio::task::spawn_blocking(move || {
                stop_and_remove_agent(runtime.as_ref(), &handle)
            })
            .await;
            if let Ok(Err(error)) = stopped {
                tracing::warn!(%error, "cancel: stopping the ACP agent failed");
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
#[allow(clippy::too_many_arguments)]
async fn interactive_automation(
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &Admitted,
    started: Started,
    mode: crate::data::automation::AutomationMode,
    tail: &mut LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
    let host = frontend.automation_host();
    let run = crate::command::automation::launch::start(start_request(
        engines,
        intent,
        admitted,
        &started.session,
        tail,
        mode,
        host,
        true,
        started.automation_channel.clone(),
    ))?;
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
#[allow(clippy::too_many_arguments)]
async fn headless_automation(
    engines: &Engines,
    intent: &SessionLaunch,
    admitted: &Admitted,
    started: Started,
    mode: crate::data::automation::AutomationMode,
    mut io: Box<dyn crate::engine::agent_runtime::AgentFrontend>,
    tail: &mut LaunchTail,
    cancel: &CancellationToken,
    frontend: &mut dyn SessionLaunchFrontend,
) -> Result<Ran, CommandError> {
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
        start_request(
            engines,
            intent,
            admitted,
            &started.session,
            tail,
            mode,
            host,
            false,
            None,
        ),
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
            if let Some(handle) = cancel_handle.take() {
                let interrupt = tokio::task::spawn_blocking(move || handle.cancel());
                drop(tokio::time::timeout_at(deadline, interrupt).await);
            }
            let runtime = engines.runtime.clone();
            let stop = tokio::task::spawn_blocking(move || {
                stop_and_remove_agent(runtime.as_ref(), &handle)
            });
            if let Ok(Ok(Err(error))) = tokio::time::timeout_at(deadline, stop).await {
                tracing::warn!(%error, "cancel: stopping the automation agent failed");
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
