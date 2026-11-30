//! `RemoteCommand` — `remote run | session start | session kill`.

use async_trait::async_trait;
use serde::Serialize;

use crate::command::commands::remote_client::RemoteClient;
use crate::command::commands::Command;
use crate::command::dispatch::{BuildContext, Engines};
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::engine::error::EngineError;

/// Build a `RemoteClient` for `addr`, pinning the locally-stored self-signed
/// cert when (a) the target is loopback AND (b) the cert PEM is on disk.
/// For non-loopback addresses we never pin — standard webpki verification
/// stays in force, and the caller is expected to use a publicly-trusted cert.
fn build_remote_client(
    engines: &Engines,
    addr: &str,
    api_key: Option<&crate::engine::auth::ApiKey>,
) -> Result<RemoteClient, CommandError> {
    let pinned: Option<String> = if RemoteClient::is_loopback_addr(addr) {
        let cert_path = engines.auth_engine.api_paths().tls_cert_file();
        std::fs::read_to_string(&cert_path).ok()
    } else {
        None
    };
    RemoteClient::new_with_pinned_cert(addr, api_key, pinned.as_deref()).map_err(CommandError::from)
}

/// Flags of `remote exec` that configure the connection to the server.
/// Every other flag it declares is an `exec` flag the server honours (the
/// catalogue leaves out the ones it cannot, so they are refused as unknown
/// flags rather than dropped), and is forwarded.
const REMOTE_TRANSPORT_FLAG_NAMES: &[&str] = &["remote", "session", "follow"];

/// The `exec` flags a `remote exec` invocation forwards to the server, as
/// argv tokens.
fn forwarded_exec_flags(ctx: &BuildContext) -> Vec<String> {
    let mut argv = ctx.flags.supplied_argv(REMOTE_TRANSPORT_FLAG_NAMES);
    for value in &ctx.set_args {
        argv.extend(["--set".into(), value.clone()]);
    }
    argv
}

#[derive(Debug, Clone)]
pub struct RemoteExecWorkflowFlags {
    /// The workflow path, resolved on the server. `None` only with `--dynamic`.
    pub workflow: Option<std::path::PathBuf>,
    pub remote_addr: Option<String>,
    pub session: Option<String>,
    pub follow: bool,
    pub api_key: Option<String>,
    /// Every other `exec workflow` flag the user supplied, as argv for the
    /// server (`--yolo`, `--model=…`, `--agent-flag=…`, …).
    pub forwarded: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteExecPromptFlags {
    /// The prompt text. `None` only when `--work-item` is forwarded.
    pub prompt: Option<String>,
    pub remote_addr: Option<String>,
    pub session: Option<String>,
    pub follow: bool,
    pub api_key: Option<String>,
    /// See [`RemoteExecWorkflowFlags::forwarded`].
    pub forwarded: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteSessionStartFlags {
    pub session_type: String,
    pub workdir: Option<String>,
    pub repo_url: Option<String>,
    pub branch: Option<String>,
    pub remote_addr: Option<String>,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteSessionKillFlags {
    pub session_id: Option<String>,
    pub remote_addr: Option<String>,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone)]
pub enum RemoteSubcommand {
    ExecWorkflow(RemoteExecWorkflowFlags),
    ExecPrompt(RemoteExecPromptFlags),
    SessionStart(RemoteSessionStartFlags),
    SessionKill(RemoteSessionKillFlags),
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteExecOutcome {
    pub command_id: String,
    pub subcommand: String,
    pub session: String,
    pub remote_addr: String,
    pub status: Option<String>,
    pub exit_code: Option<i64>,
    /// Whether the client followed the command (`--follow`). Only a followed
    /// command's result decides the client's exit code.
    pub followed: bool,
    /// The follow ended before the server's `done` event: reconnects were
    /// exhausted or the stream broke the protocol. Exits non-zero even when
    /// the status lookup afterwards reports `done`, since output was lost.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub follow_incomplete: bool,
}

impl RemoteExecOutcome {
    /// The client's exit code. Without `--follow` the command was only
    /// submitted, which succeeded: 0. With `--follow` it is the remote
    /// command's own non-zero exit code, else 0 only for a command that
    /// finished `done`; a failed or cancelled command, or one still running
    /// because following stopped early, exits 1. An incomplete follow exits
    /// non-zero even if the command later reports `done`.
    pub fn client_exit_code(&self) -> i32 {
        if !self.followed {
            return 0;
        }
        match (self.exit_code, self.status.as_deref()) {
            (Some(code), _) if code != 0 => i32::try_from(code).unwrap_or(1),
            _ if self.follow_incomplete => 1,
            (_, Some("done")) => 0,
            _ => 1,
        }
    }
}

impl RemoteOutcome {
    /// See [`RemoteExecOutcome::client_exit_code`]; session commands that
    /// returned an outcome succeeded.
    pub fn exit_code(&self) -> i32 {
        match self {
            RemoteOutcome::ExecWorkflow(o) | RemoteOutcome::ExecPrompt(o) => o.client_exit_code(),
            RemoteOutcome::SessionStart(_) | RemoteOutcome::SessionKill(_) => 0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteSessionStartOutcome {
    pub session_id: String,
    pub remote_addr: String,
    pub setup_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteSessionKillOutcome {
    pub session_id: String,
    pub remote_addr: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", content = "payload")]
pub enum RemoteOutcome {
    ExecWorkflow(RemoteExecOutcome),
    ExecPrompt(RemoteExecOutcome),
    SessionStart(RemoteSessionStartOutcome),
    SessionKill(RemoteSessionKillOutcome),
}

/// Frontend hooks for the `remote` command family. Default impls return safe
/// non-interactive choices (first option / declined save) so API dispatch
/// "just works"; CLI/TUI override to actually prompt.
pub trait RemoteCommandFrontend: UserMessageSink + Send + Sync {
    /// Present a remote session's ready summary.
    ///
    /// Data down, rendering in Layer 3 (WI 0114 F-23): this used to be a box
    /// string composed here in Layer 2, from a third row list that did not
    /// match either frontend's. The default writes one line per row through
    /// the sink; a frontend that draws the local `ready` summary as a box
    /// overrides it so a remote session looks like a local one.
    fn report_ready_summary(&mut self, summary: &crate::data::ready_summary::ReadySummary) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: format!("Ready Summary ({})", summary.runtime_name),
        });
        for (label, status) in summary.rows() {
            self.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!("{label}: {}", status.label()),
            });
        }
    }

    /// Choose one of multiple sessions reported by the server. Default: first.
    fn ask_session_picker(&mut self, sessions: &[String]) -> Result<String, CommandError> {
        sessions
            .first()
            .cloned()
            .ok_or(CommandError::RemoteSessionMissing)
    }

    /// Choose one of the user's saved working directories. Default: first.
    fn ask_saved_dir_picker(&mut self, dirs: &[String]) -> Result<String, CommandError> {
        dirs.first()
            .cloned()
            .ok_or_else(|| CommandError::MissingRequiredArgument {
                command: vec!["remote".into(), "session".into(), "start".into()],
                argument: "dir".into(),
            })
    }

    /// Choose which session to kill from a list. Default: first.
    fn ask_session_kill_picker(&mut self, sessions: &[String]) -> Result<String, CommandError> {
        sessions
            .first()
            .cloned()
            .ok_or(CommandError::RemoteSessionMissing)
    }

    /// Should the just-used directory be persisted to the user's saved-dirs
    /// list? Default: no — API mode never persists side-effects without
    /// an explicit signal.
    fn confirm_save_dir(&mut self, _dir: &str) -> Result<bool, CommandError> {
        Ok(false)
    }
}

/// A one-shot signal that stops a `--follow` locally (detaches). Production
/// listens for Ctrl-C; an embedder or test may supply its own.
pub type FollowInterrupt = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

pub struct RemoteCommand {
    sub: RemoteSubcommand,
    engines: Engines,
    session: crate::data::session::Session,
    /// Replaces the Ctrl-C listener of `--follow`; `None` listens for Ctrl-C.
    follow_interrupt: Option<FollowInterrupt>,
}

impl RemoteCommand {
    pub fn new(
        sub: RemoteSubcommand,
        engines: Engines,
        session: crate::data::session::Session,
    ) -> Self {
        Self {
            sub,
            engines,
            session,
            follow_interrupt: None,
        }
    }

    /// Detach a `--follow` when `interrupt` completes instead of on Ctrl-C.
    pub fn with_follow_interrupt(mut self, interrupt: FollowInterrupt) -> Self {
        self.follow_interrupt = Some(interrupt);
        self
    }

    /// Construct from the catalogue-resolved input (WI 0113 F-10). The four
    /// `remote` leaves share one entry point, selected by the caller's
    /// canonical path; `--type` takes its `"local"` from the catalogue.
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let path = ctx.caller.path();
        let sub = match path.as_slice() {
            ["remote", "exec", "workflow"] => {
                // As on `exec workflow`, the path may be omitted only with
                // `--dynamic`, where the server's leader designs the workflow.
                let workflow = ctx.args.get("workflow").map(std::path::PathBuf::from);
                if workflow.is_none() && !ctx.flags.bool("dynamic") {
                    return Err(CommandError::missing_required_argument(
                        &["remote", "exec", "workflow"],
                        "workflow",
                    ));
                }
                RemoteSubcommand::ExecWorkflow(RemoteExecWorkflowFlags {
                    workflow,
                    remote_addr: ctx.remote_target.clone(),
                    session: ctx.flags.string("session"),
                    follow: ctx.flags.bool("follow"),
                    api_key: None,
                    forwarded: forwarded_exec_flags(ctx),
                })
            }
            ["remote", "exec", "prompt"] => {
                // As on `exec prompt`, `--work-item` alone is a valid prompt.
                // Its value is forwarded as written (in `forwarded`) and
                // resolved by the server against its own repo config.
                let prompt = ctx
                    .args
                    .get("prompt")
                    .filter(|prompt| !prompt.trim().is_empty())
                    .map(str::to_string);
                if prompt.is_none() && ctx.flags.string("work-item").is_none() {
                    return Err(CommandError::missing_required_argument(
                        &["remote", "exec", "prompt"],
                        "prompt",
                    ));
                }
                RemoteSubcommand::ExecPrompt(RemoteExecPromptFlags {
                    prompt,
                    remote_addr: ctx.remote_target.clone(),
                    session: ctx.flags.string("session"),
                    follow: ctx.flags.bool("follow"),
                    api_key: None,
                    forwarded: forwarded_exec_flags(ctx),
                })
            }
            ["remote", "session", "start"] => {
                RemoteSubcommand::SessionStart(RemoteSessionStartFlags {
                    session_type: ctx.flags.require_str("type")?,
                    workdir: ctx.flags.string("workdir"),
                    repo_url: ctx.flags.string("repo-url"),
                    branch: ctx.flags.string("branch"),
                    remote_addr: ctx.remote_target.clone(),
                    api_key: None,
                })
            }
            ["remote", "session", "kill"] => {
                RemoteSubcommand::SessionKill(RemoteSessionKillFlags {
                    session_id: ctx.args.get("session_id").map(str::to_string),
                    remote_addr: ctx.remote_target.clone(),
                    api_key: None,
                })
            }
            _ => return Err(CommandError::unknown_command(&ctx.path())),
        };
        Ok(Self::new(sub, ctx.engines.clone(), ctx.session.clone()))
    }

    pub fn subcommand(&self) -> &RemoteSubcommand {
        &self.sub
    }
}

impl RemoteSubcommand {
    /// The `--remote-addr` value this invocation passed, if any.
    fn remote_addr_flag(&self) -> Option<&str> {
        match self {
            RemoteSubcommand::ExecWorkflow(f) => f.remote_addr.as_deref(),
            RemoteSubcommand::ExecPrompt(f) => f.remote_addr.as_deref(),
            RemoteSubcommand::SessionStart(f) => f.remote_addr.as_deref(),
            RemoteSubcommand::SessionKill(f) => f.remote_addr.as_deref(),
        }
    }
}

/// Add what to do next to a refused connection. The awman API server listens
/// on loopback only, so a refused connection to another machine almost always
/// means nothing is forwarding that port.
fn explain_unreachable(addr: Option<&str>, error: CommandError) -> CommandError {
    let (Some(addr), CommandError::RemoteConnectionRefused(reason)) = (addr, &error) else {
        return error;
    };
    let hint = if RemoteClient::is_loopback_addr(addr) {
        format!(
            "is the awman daemon running on this machine at {addr} with its network listener on? Start it with `awman daemon start` and set `daemon.network.listeners.default.enabled true`"
        )
    } else {
        format!(
            "the awman API server listens on 127.0.0.1 only, so {addr} must be an SSH tunnel \
             (`ssh -N -L 9876:127.0.0.1:9876 <server-host>`, then use https://127.0.0.1:9876) \
             or a reverse proxy running on the server host"
        )
    };
    CommandError::RemoteConnectionRefused(format!("{reason}; {hint}"))
}

#[async_trait]
impl Command for RemoteCommand {
    type Frontend = Box<dyn RemoteCommandFrontend>;
    type Outcome = RemoteOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let session = self.session;
        let addr = resolve_addr(&session, self.sub.remote_addr_flag()).ok();
        let result = match self.sub {
            RemoteSubcommand::ExecWorkflow(f) => {
                run_remote_exec_workflow(
                    &session,
                    &self.engines,
                    f,
                    self.follow_interrupt,
                    &mut *frontend,
                )
                .await
            }
            RemoteSubcommand::ExecPrompt(f) => {
                run_remote_exec_prompt(
                    &session,
                    &self.engines,
                    f,
                    self.follow_interrupt,
                    &mut *frontend,
                )
                .await
            }
            RemoteSubcommand::SessionStart(f) => {
                run_session_start(&session, &self.engines, f, &mut *frontend).await
            }
            RemoteSubcommand::SessionKill(f) => {
                run_session_kill(&session, &self.engines, f, &mut *frontend).await
            }
        };
        let outcome = result.map_err(|e| explain_unreachable(addr.as_deref(), e))?;
        frontend.replay_queued();
        Ok(outcome)
    }
}

fn resolve_addr(
    session: &crate::data::session::Session,
    flag: Option<&str>,
) -> Result<String, CommandError> {
    session
        .effective_config()
        .remote_target(flag.filter(|s| !s.is_empty()))
        .map(|target| target.url)
        .map_err(CommandError::Data)
}

fn resolve_session_id(
    session: &crate::data::session::Session,
    flag: Option<&str>,
) -> Result<String, CommandError> {
    if let Some(s) = flag.filter(|s| !s.is_empty()) {
        return Ok(s.to_string());
    }
    session
        .effective_config()
        .remote_session()
        .ok_or(CommandError::RemoteSessionMissing)
}

struct RemoteExecParams<'a> {
    exec: crate::command::commands::remote_client::ExecArg,
    subcommand_name: &'a str,
    extra_args: Vec<String>,
    remote_addr: Option<&'a str>,
    session_flag: Option<&'a str>,
    follow: bool,
}

fn follow_error(
    error: Option<String>,
    result: Option<&crate::data::fs::api_db::CommandResult>,
) -> Option<String> {
    error.or_else(|| {
        result.and_then(|result| {
            result
                .failure
                .as_ref()
                .map(|failure| failure.message.clone())
        })
    })
}

async fn run_remote_exec(
    session: &crate::data::session::Session,
    engines: &Engines,
    params: RemoteExecParams<'_>,
    interrupt: Option<FollowInterrupt>,
    frontend: &mut dyn UserMessageSink,
) -> Result<RemoteExecOutcome, CommandError> {
    use crate::command::commands::remote_client::{ExecJobResponse, ExecutionEventSink};
    use crate::data::execution_event::{CommandStatusKind, EventPayload};
    use crate::engine::remote::{FollowEnd, ReconnectNotice};

    let subcommand_name = params.subcommand_name;
    let target = session
        .effective_config()
        .remote_target(params.remote_addr)?;
    let addr = target.url;
    let session_id = resolve_session_id(session, params.session_flag)?;
    let api_key = target
        .api_key
        .as_deref()
        .map(crate::engine::auth::ApiKey::from_string);
    let client = build_remote_client(engines, &addr, api_key.as_ref())?;

    let ExecJobResponse { command_id, .. } = if session.project_membership().is_some() {
        let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
        let mut intent = pin.launch_ref(String::new());
        intent.admission_token = None;
        let request = params.exec.into_request(&params.extra_args);
        let admitted = client.admit_project(&intent, &request).await?;
        client
            .submit_project_command(&session_id, &request, &admitted)
            .await?
    } else {
        client
            .exec_job(&session_id, params.exec, &params.extra_args)
            .await?
    };

    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("Command submitted: {command_id}"),
    });

    let mut follow_exit_code: Option<i32> = None;
    let mut follow_result: Option<crate::data::fs::api_db::CommandResult> = None;
    let mut follow_incomplete = false;
    // The user detached: return at once with what the follow observed. A
    // fresh status lookup here could wait for the full request timeout.
    let mut detached = false;

    if params.follow {
        frontend.write_message(UserMessage {
            level: MessageLevel::Info,
            text: "Streaming logs from server...".into(),
        });

        // Sink that routes typed events to stdout/stderr appropriately and
        // captures the final exit code.
        struct FollowSink<'a> {
            sink: &'a mut dyn UserMessageSink,
            exit_code: &'a mut Option<i32>,
            result: &'a mut Option<crate::data::fs::api_db::CommandResult>,
            /// Step names seen in `source` (WI 0137 §5). Once a second step
            /// appears (a parallel group, or later steps), output lines are
            /// prefixed with the step that wrote them.
            steps_seen: std::collections::HashSet<String>,
        }
        impl FollowSink<'_> {
            fn step_prefix(
                &mut self,
                event: &crate::data::execution_event::ExecutionEvent,
            ) -> String {
                let Some(step) = event.source.as_ref().and_then(|s| s.step_name.as_deref()) else {
                    return String::new();
                };
                if !self.steps_seen.contains(step) {
                    self.steps_seen.insert(step.to_string());
                }
                if self.steps_seen.len() > 1 {
                    format!("[{step}] ")
                } else {
                    String::new()
                }
            }
        }
        impl ExecutionEventSink for FollowSink<'_> {
            fn on_reconnecting(&mut self, notice: &ReconnectNotice) {
                let resume = notice
                    .resume_from
                    .map(|cursor| format!(", resuming after event {cursor}"))
                    .unwrap_or_default();
                self.sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!(
                        "Event stream interrupted ({}); reconnecting in {}s (attempt {}/{}{resume})...",
                        notice.reason,
                        notice.delay.as_secs(),
                        notice.attempt,
                        notice.max_attempts,
                    ),
                });
            }

            fn on_event(&mut self, event: crate::data::execution_event::ExecutionEvent) -> bool {
                let prefix = self.step_prefix(&event);
                match event.payload {
                    EventPayload::AgentCredentialsChanged { .. } | EventPayload::AgentExecutionReplaced { .. } | EventPayload::AgentState { .. } | EventPayload::AgentIdentity { .. } | EventPayload::AgentTurnStarted { .. } | EventPayload::AgentTurnCompleted { .. } => {},
                    EventPayload::StdoutLine(line) => {
                        println!("{prefix}{line}");
                    }
                    EventPayload::StderrLine(line) => {
                        eprintln!("{prefix}{line}");
                    }
                    EventPayload::StatusMessage { phase, message } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!("[{phase}] {message}"),
                        });
                    }
                    // WI 0145: one line per scheduled push retry.
                    payload @ EventPayload::PushRetry { .. } => {
                        if let Some(text) = payload.to_plain_text() {
                            self.sink.write_message(UserMessage {
                                level: MessageLevel::Warning,
                                text: format!("[push] {text}"),
                            });
                        }
                    }
                    // WI 0163: a stale image could not be rebuilt.
                    payload @ EventPayload::ImageStale(_) => {
                        if let Some(text) = payload.to_plain_text() {
                            self.sink.write_message(UserMessage {
                                level: MessageLevel::Warning,
                                text,
                            });
                        }
                    }
                    EventPayload::WorkflowStepTransition {
                        step_name,
                        step_index,
                        to_status,
                        ..
                    } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!("[step {step_index}] {step_name} → {to_status}"),
                        });
                    }
                    EventPayload::WorkflowPhaseTransition { ref phase, .. } if phase != "main" => {}
                    EventPayload::WorkflowPhaseTransition {
                        phase,
                        step_desc,
                        status,
                    } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!("[{phase}] {step_desc} → {status}"),
                        });
                    }
                    EventPayload::WorkflowParallelStepLaunched {
                        step_name,
                        agent,
                        model,
                        ..
                    } => {
                        let model_suffix = model
                            .as_deref()
                            .map(|m| format!("::{m}"))
                            .unwrap_or_default();
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!(
                                "[parallel] {step_name} launched ({agent}{model_suffix})"
                            ),
                        });
                    }
                    EventPayload::WorkflowParallelStepExited {
                        step_name,
                        exit_code,
                        ..
                    } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!("[parallel] {step_name} exited (exit {exit_code})"),
                        });
                    }
                    EventPayload::WorkflowParallelGroupFinished => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: "[parallel] group finished".to_string(),
                        });
                    }
                    EventPayload::StepActivity { kind, summary } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!("{prefix}[activity] {kind}: {summary}"),
                        });
                    }
                    EventPayload::CommandStatus {
                        status,
                        exit_code,
                        error,
                        result,
                    } => {
                        let status = result.as_ref().and_then(|r| r.outcome).unwrap_or(status);
                        let exit_code = result.as_ref().and_then(|r| r.exit_code).or(exit_code);
                        let error = follow_error(error, result.as_deref());
                        if let Some(value) = result {
                            *self.result = Some(*value);
                        }
                        if let Some(code) = exit_code {
                            *self.exit_code = Some(code);
                        }
                        let mut text = format!("[status] {status}");
                        if let Some(err) = error {
                            text.push_str(&format!(" ({err})"));
                        }
                        let level = if matches!(
                            status,
                            CommandStatusKind::Error | CommandStatusKind::Aborted
                        ) {
                            MessageLevel::Error
                        } else {
                            MessageLevel::Info
                        };
                        self.sink.write_message(UserMessage { level, text });
                    }
                    EventPayload::WorkflowPrerequisites { report, .. } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: format!("[prerequisites] {}", report.summary_line()),
                        });
                    }
                    EventPayload::Done => {}
                    // WI 0141: the worker's `program_status` event reaches the
                    // sink as one status line per state change. Terminal
                    // lifecycle events are not printed.
                    EventPayload::ProgramStatus {
                        state, kind, msg, ..
                    } => {
                        self.sink.write_message(UserMessage {
                            level: MessageLevel::Info,
                            text: program_status_line(state, kind, msg.as_deref()),
                        });
                    }
                    EventPayload::TerminalOpened { .. }
                    | EventPayload::TerminalClosed { .. }
                    | EventPayload::TerminalControl { .. }
                    | EventPayload::TerminalViewerDetached { .. }
                    // WI 0143: snapshots are for Workflow Overview clients.
                    | EventPayload::WorkflowState(_) => {}
                }
                false
            }
        }

        let cancel = tokio_util::sync::CancellationToken::new();
        let mut sink = FollowSink {
            sink: frontend,
            exit_code: &mut follow_exit_code,
            result: &mut follow_result,
            steps_seen: std::collections::HashSet::new(),
        };

        // Ctrl-C cancels the follow locally. The listener is a future joined
        // with the follow, not a task, so it is dropped when the follow ends;
        // nothing is sent to the server and the command keeps running there.
        let ctrl_c = async move {
            if let Some(interrupt) = interrupt {
                interrupt.await;
            } else if tokio::signal::ctrl_c().await.is_err() {
                // No signal support: never fire.
                std::future::pending::<()>().await;
            }
        };
        let policy = crate::engine::remote::ReconnectPolicy::default();
        let report = crate::engine::remote::run_cancellable(
            &cancel,
            ctrl_c,
            client.follow_job_events(&command_id, &mut sink, &cancel, &policy),
        )
        .await;

        let status_hint = format!(
            "awman remote exec {subcommand_name} --session {session_id} --job {command_id} status"
        );
        if report.malformed > 0 {
            let first = report
                .first_malformed
                .as_deref()
                .unwrap_or("unknown reason");
            sink.sink.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "{} events could not be decoded and were skipped (first: {first})",
                    report.malformed
                ),
            });
        }
        match report.end {
            FollowEnd::Done => {}
            FollowEnd::Detached => {
                detached = true;
                sink.sink.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!(
                        "Follow interrupted. Job is still running server-side. \
                         Check status with: {status_hint}"
                    ),
                });
            }
            FollowEnd::Incomplete {
                reconnects,
                last_error,
            } => {
                follow_incomplete = true;
                sink.sink.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!(
                        "Follow incomplete: the event stream ended before the command finished \
                         and {reconnects} reconnect attempts failed. The job may still be running. \
                         Check status with: {status_hint} (last error: {last_error})"
                    ),
                });
            }
            FollowEnd::Failed(e) => {
                follow_incomplete = true;
                sink.sink.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!(
                        "Follow stopped: {}. The job may still be running. \
                         Check status with: {status_hint}",
                        CommandError::from(e)
                    ),
                });
            }
        }
    }

    let (status, exit_code) = if let Some(result) = follow_result {
        let status = result.outcome.map(|outcome| {
            match outcome {
                CommandStatusKind::Done => "done",
                CommandStatusKind::Cancelled => "cancelled",
                _ => "error",
            }
            .to_string()
        });
        (status, result.exit_code.or(follow_exit_code).map(i64::from))
    } else if detached {
        (None, follow_exit_code.map(i64::from))
    } else {
        match client.get_command(&command_id).await {
            Ok(r) => (
                r.body["status"].as_str().map(|s| s.to_string()),
                r.body["exit_code"]
                    .as_i64()
                    .or_else(|| follow_exit_code.map(|c| c as i64)),
            ),
            Err(_) => (None, follow_exit_code.map(|c| c as i64)),
        }
    };

    Ok(RemoteExecOutcome {
        command_id,
        subcommand: subcommand_name.to_string(),
        session: session_id,
        remote_addr: addr,
        status,
        exit_code,
        followed: params.follow,
        follow_incomplete,
    })
}

async fn run_remote_exec_workflow(
    session: &crate::data::session::Session,
    engines: &Engines,
    flags: RemoteExecWorkflowFlags,
    interrupt: Option<FollowInterrupt>,
    frontend: &mut dyn UserMessageSink,
) -> Result<RemoteOutcome, CommandError> {
    use crate::command::commands::remote_client::ExecArg;
    let workflow = flags
        .workflow
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    let outcome = run_remote_exec(
        session,
        engines,
        RemoteExecParams {
            exec: ExecArg::Workflow(workflow),
            subcommand_name: "workflow",
            extra_args: flags.forwarded,
            remote_addr: flags.remote_addr.as_deref(),
            session_flag: flags.session.as_deref(),
            follow: flags.follow,
        },
        interrupt,
        frontend,
    )
    .await?;

    Ok(RemoteOutcome::ExecWorkflow(outcome))
}

async fn run_remote_exec_prompt(
    session: &crate::data::session::Session,
    engines: &Engines,
    flags: RemoteExecPromptFlags,
    interrupt: Option<FollowInterrupt>,
    frontend: &mut dyn UserMessageSink,
) -> Result<RemoteOutcome, CommandError> {
    use crate::command::commands::remote_client::ExecArg;
    let outcome = run_remote_exec(
        session,
        engines,
        RemoteExecParams {
            exec: ExecArg::Prompt(flags.prompt),
            subcommand_name: "prompt",
            extra_args: flags.forwarded,
            remote_addr: flags.remote_addr.as_deref(),
            session_flag: flags.session.as_deref(),
            follow: flags.follow,
        },
        interrupt,
        frontend,
    )
    .await?;

    Ok(RemoteOutcome::ExecPrompt(outcome))
}

async fn run_session_start(
    session: &crate::data::session::Session,
    engines: &Engines,
    flags: RemoteSessionStartFlags,
    frontend: &mut dyn RemoteCommandFrontend,
) -> Result<RemoteOutcome, CommandError> {
    use crate::command::commands::remote_client::StartSessionRequest;

    let target = session
        .effective_config()
        .remote_target(flags.remote_addr.as_deref())?;
    let addr = target.url;
    let api_key = target
        .api_key
        .as_deref()
        .map(crate::engine::auth::ApiKey::from_string);
    let client = build_remote_client(engines, &addr, api_key.as_ref())?;

    let session_type = flags.session_type.to_lowercase();
    let req =
        if session.project_membership().is_some() {
            if flags.workdir.is_some() || flags.repo_url.is_some() || flags.branch.is_some() {
                return Err(CommandError::ProjectRemoteMissing {
                reason:
                    "project sessions use target bindings; omit --workdir, --repo-url and --branch"
                        .into(),
            });
            }
            let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
            let mut intent = pin.launch_ref(String::new());
            intent.admission_token = None;
            let request = crate::engine::remote::client::StartCommandRequest {
                interaction: None,
                subcommand: "chat".into(),
                args: Vec::new(),
                labels: Default::default(),
            };
            let project = client.admit_project(&intent, &request).await?;
            StartSessionRequest {
                session_type: "local".into(),
                project: Some(project),
                ..Default::default()
            }
        } else {
            match session_type.as_str() {
                "local" => {
                    let workdir = flags.workdir.clone().ok_or_else(|| {
                        CommandError::MissingRequiredArgument {
                            command: vec!["remote".into(), "session".into(), "start".into()],
                            argument: "workdir".into(),
                        }
                    })?;
                    StartSessionRequest {
                        session_type: "local".into(),
                        workdir: Some(workdir),
                        repo_url: None,
                        branch: None,
                        ..Default::default()
                    }
                }
                "remote" => {
                    let repo_url = flags.repo_url.clone().ok_or_else(|| {
                        CommandError::MissingRequiredArgument {
                            command: vec!["remote".into(), "session".into(), "start".into()],
                            argument: "repo-url".into(),
                        }
                    })?;
                    StartSessionRequest {
                        session_type: "remote".into(),
                        workdir: None,
                        repo_url: Some(repo_url),
                        branch: flags.branch.clone(),
                        ..Default::default()
                    }
                }
                other => {
                    return Err(CommandError::Other(format!(
                        "--type must be 'local' or 'remote'; got '{other}'"
                    )));
                }
            }
        };

    // Detached-HEAD warning: only relevant for local sessions.
    if session_type == "local" && engines.git_engine.is_detached_head(session.git_root()) {
        frontend.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: "detached HEAD — proceeding".into(),
        });
    }

    let resp = client.start_session(&req).await?;
    let session_id = resp.session_id;

    frontend.write_message(UserMessage {
        level: MessageLevel::Success,
        text: format!("Session created: {session_id}"),
    });

    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("Waiting for session {session_id} setup to complete..."),
    });

    let interrupted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let interrupted_clone = interrupted.clone();
    let ctrlc_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        interrupted_clone.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    let mut last_status_str = String::new();
    let mut printed_steps: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    loop {
        if interrupted.load(std::sync::atomic::Ordering::Relaxed) {
            ctrlc_task.abort();
            frontend.write_message(UserMessage {
                level: MessageLevel::Warning,
                text: format!(
                    "Polling interrupted. Session setup is still running server-side. \
                     Check status with: awman remote session status {session_id}"
                ),
            });
            return Ok(RemoteOutcome::SessionStart(RemoteSessionStartOutcome {
                session_id,
                remote_addr: addr,
                setup_status: None,
            }));
        }

        // Poll first so a session that is already in a terminal state exits
        // immediately, then sleep before the next iteration.
        let status_resp = match client.get_session(&session_id).await {
            Ok(s) => s,
            Err(e) => {
                frontend.write_message(UserMessage {
                    level: MessageLevel::Warning,
                    text: format!("Failed to poll status: {e}"),
                });
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                continue;
            }
        };
        let st = status_resp.state;
        let status_str = st.status.as_str().to_string();
        let stage = st.current_stage.clone().unwrap_or_default();
        if status_str != last_status_str || !stage.is_empty() {
            frontend.write_message(UserMessage {
                level: MessageLevel::Info,
                text: format!("[{status_str}] {stage}"),
            });
            last_status_str = status_str.clone();
        }

        // Print any newly-updated step statuses.
        for entry in &st.ready_step_statuses {
            let key = entry.step.clone();
            let val = format!("{:?}", entry.status);
            match printed_steps.get(&key) {
                Some(prev) if prev == &val => continue,
                _ => {
                    printed_steps.insert(key.clone(), val.clone());
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Info,
                        text: format!("  {key:<20} {val}"),
                    });
                }
            }
        }

        match st.status {
            crate::data::session_setup_event::SessionSetupStatus::Ready => {
                ctrlc_task.abort();
                // The summary goes to the frontend as data; how it is drawn
                // is Layer 3's (F-23). Layer 2 used to build the box itself.
                if let Some(summary) = &st.ready_summary {
                    frontend.report_ready_summary(summary);
                }
                frontend.write_message(UserMessage {
                    level: MessageLevel::Success,
                    text: format!("Session {session_id} is ready."),
                });
                return Ok(RemoteOutcome::SessionStart(RemoteSessionStartOutcome {
                    session_id,
                    remote_addr: addr,
                    setup_status: Some("ready".into()),
                }));
            }
            crate::data::session_setup_event::SessionSetupStatus::Failed => {
                ctrlc_task.abort();
                // Print partial step table if any.
                if !st.ready_step_statuses.is_empty() {
                    let mut text = String::from("Partial step status:\n");
                    for entry in &st.ready_step_statuses {
                        text.push_str(&format!("  {:<20} {:?}\n", entry.step, entry.status));
                    }
                    frontend.write_message(UserMessage {
                        level: MessageLevel::Error,
                        text,
                    });
                }
                let err_msg = st
                    .error
                    .as_ref()
                    .map(|e| format!("{}: {}", e.stage, e.message))
                    .unwrap_or_else(|| "unknown error".into());
                frontend.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("Session setup failed: {err_msg}"),
                });
                return Err(CommandError::Other(format!(
                    "Session setup failed: {err_msg}"
                )));
            }
            _ => {} // non-terminal, keep polling
        }

        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

async fn run_session_kill(
    session: &crate::data::session::Session,
    engines: &Engines,
    flags: RemoteSessionKillFlags,
    frontend: &mut dyn UserMessageSink,
) -> Result<RemoteOutcome, CommandError> {
    let session_id = flags
        .session_id
        .ok_or_else(|| CommandError::MissingRequiredArgument {
            command: vec!["remote".into(), "session".into(), "kill".into()],
            argument: "session_id".into(),
        })?;

    let target = session
        .effective_config()
        .remote_target(flags.remote_addr.as_deref())?;
    let addr = target.url;
    let api_key = target
        .api_key
        .as_deref()
        .map(crate::engine::auth::ApiKey::from_string);
    let client = build_remote_client(engines, &addr, api_key.as_ref())?;

    match client.kill_session(&session_id).await {
        Ok(()) => {}
        Err(EngineError::RemoteHttpStatus { status: 404, .. }) => {}
        Err(EngineError::RemoteHttpStatus { status, body }) => {
            return Err(CommandError::RemoteSessionKillFailed {
                session_id,
                reason: format!("HTTP {status}: {body}"),
            });
        }
        Err(other) => {
            return Err(CommandError::RemoteSessionKillFailed {
                session_id,
                reason: other.to_string(),
            });
        }
    }

    frontend.write_message(UserMessage {
        level: MessageLevel::Success,
        text: format!("Session {} killed.", session_id),
    });

    Ok(RemoteOutcome::SessionKill(RemoteSessionKillOutcome {
        session_id,
        remote_addr: addr,
    }))
}

/// The one-line wording for a worker's `program_status` event: "Agent is
/// waiting for permission: <msg>". `msg` is untrusted agent text: it is
/// printed as plain characters, control and invisible characters removed.
fn program_status_line(
    state: crate::data::program_status::ProgramState,
    kind: Option<crate::data::program_status::BlockedKind>,
    msg: Option<&str>,
) -> String {
    use crate::data::program_status::{BlockedKind, ProgramState};
    let head = match (state, kind) {
        (ProgramState::Blocked, Some(BlockedKind::Permission)) => "Agent is waiting for permission",
        (ProgramState::Blocked, Some(BlockedKind::Question)) => "Agent is waiting for an answer",
        (ProgramState::Blocked, Some(BlockedKind::Auth)) => "Agent is waiting for you to log in",
        (ProgramState::Blocked, None) => "Agent is waiting for input",
        (ProgramState::Error, _) => "Agent reported an error",
        (ProgramState::Done, _) => "Agent reported done",
        (ProgramState::Idle, _) => "Agent is idle",
        (ProgramState::Working, _) => "Agent is working",
    };
    let msg: String = crate::data::program_status::strip_invisible(msg.unwrap_or_default())
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    if msg.trim().is_empty() {
        head.to_string()
    } else {
        format!("{head}: {}", msg.trim())
    }
}
