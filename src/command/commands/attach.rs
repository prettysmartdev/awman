//! `awman attach <terminal-id | command-id | task-id> [--step NAME]
//! [--read-only] [--annotation k=v]...` (WI 0141).
//!
//! Replaces `agents attach` and folds in `squad attach`'s resolver:
//! `awman squad attach <task>` is a shortcut for `awman attach task_…`. The
//! command resolves the target through Layer 2's `TerminalOperations`, opens
//! the terminal over the daemon's local socket (`engine::remote::
//! terminal_client`) and hands the frame stream to its frontend. The
//! attaching process never owns the agent: detaching ends only the viewer.

use async_trait::async_trait;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::command::commands::squad::gateway::TaskGateway;
use crate::command::commands::Command;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::DataPaths;
use crate::data::ids::{TaskId, TerminalId};
use crate::data::message::UserMessageSink;
use crate::data::terminal::{
    parse_annotations, Annotations, AttachTarget, DetachReason, HostOutputPolicy,
    TerminalClientFrame, TerminalRecord, TerminalState,
};
use crate::data::wire::List;
use crate::engine::remote::local::{discover, LocalClient};
use crate::engine::remote::terminal_client::{TerminalClientOptions, TerminalStream};

/// Flag and argument names in the catalogue (`catalogue::attach`).
pub const ARG_ID: &str = "id";
pub const FLAG_STEP: &str = "step";
pub const FLAG_READ_ONLY: &str = "read-only";
pub const FLAG_ANNOTATION: &str = "annotation";

mod follow;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachViewState {
    Resolving,
    WaitingForTerminal,
    Live,
    BetweenTerminals,
    WorkflowStateMissing,
    DaemonUnreachable,
    Ended(super::squad::attach::TaskAttachEnd),
}

impl AttachViewState {
    pub fn message(&self) -> String {
        match self {
            Self::Resolving | Self::WaitingForTerminal => {
                super::squad::attach::WAITING_FOR_TERMINAL.into()
            }
            Self::Live => "Following this run — Ctrl-\\ detaches.".into(),
            Self::BetweenTerminals => "Waiting for the next agent terminal…".into(),
            Self::WorkflowStateMissing => {
                "No workflow state for this run yet. Waiting for the next agent terminal…".into()
            }
            Self::DaemonUnreachable => {
                "squad daemon not reachable — view frozen; Ctrl-\\ detaches".into()
            }
            Self::Ended(end) => end.message(Default::default()),
        }
    }
}

pub struct AttachSlot {
    pub step_name: String,
    pub launch: crate::data::launch_metadata::LaunchFacts,
    pub container: String,
}

impl AttachSlot {
    pub fn from_record(step_name: String, record: &TerminalRecord) -> Self {
        Self {
            step_name,
            launch: record.launch_facts(),
            container: record
                .source
                .as_ref()
                .and_then(|s| s.container.clone())
                .unwrap_or_else(|| record.id.to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachOutcome {
    pub terminal_id: Option<TerminalId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_end: Option<super::squad::attach::TaskAttachEnd>,
    /// `0` after a normal detach; the agent's exit code when the terminal
    /// exited while attached.
    pub exit_code: i32,
    pub detach_reason: DetachReason,
}

/// What the frontend provides: raw terminal I/O and the hang-up signal.
/// Presentation only — the filter policy and grant rules are the command's.
#[async_trait]
pub trait AttachCommandFrontend: UserMessageSink + Send {
    fn follows_run(&self) -> bool {
        false
    }

    fn attach_view_state(&mut self, state: AttachViewState) {
        self.attach_status(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Info,
            text: state.message(),
        });
    }

    fn publish_workflow(&mut self, _state: &crate::data::workflow_state::WorkflowState) {}

    fn remove_terminal_slot(&mut self, _step_name: &str) {}

    fn bind_terminal_slot(
        &mut self,
        slot: AttachSlot,
        stream: TerminalStream,
        read_only: bool,
        policy: HostOutputPolicy,
        _cancel: CancellationToken,
    ) -> Result<tokio::task::JoinHandle<()>, CommandError> {
        self.bind_terminal(slot, stream, read_only, policy)
    }
    /// Start the attach session. The returned token ends it on Ctrl-C (a
    /// `user` detach); the TUI cancels it when the tab closes.
    fn begin_attach(&mut self, terminal_id: &TerminalId) -> CancellationToken;

    /// Called before lookup so the local viewer can be detached during startup.
    fn begin_resolve(&mut self, _target: &str) -> CancellationToken {
        self.begin_attach(&TerminalId::new())
    }

    fn attach_status(&mut self, message: crate::data::message::UserMessage) {
        self.write_message(message);
    }

    /// Replace startup progress when the command has selected an open terminal.
    fn terminal_ready(&mut self) {}

    /// Fires when the attach loses its own terminal (SIGHUP, stdout closed),
    /// so the command can say `detached{reason: hangup}` before exiting.
    fn hangup(&self) -> CancellationToken;

    /// Bind the terminal stream to the frontend's I/O. `read_only` drops
    /// stdin, never requests the grant and never resizes. `policy` is applied
    /// through `HostOutputFilter` whenever stdout is a TTY; there is no flag.
    fn bind_terminal(
        &mut self,
        slot: AttachSlot,
        stream: TerminalStream,
        read_only: bool,
        policy: HostOutputPolicy,
    ) -> Result<tokio::task::JoinHandle<()>, CommandError>;

    /// The attach session ended; restore whatever `bind_terminal` changed.
    fn end_attach(&mut self);

    /// Exit code when the terminal itself closed during this viewer session.
    fn terminal_exit_code(&self) -> i32 {
        0
    }
}

pub struct AttachCommand {
    target: AttachTarget,
    step: Option<String>,
    read_only: bool,
    annotations: Annotations,
    host_output_policy: HostOutputPolicy,
    task_name: Option<String>,
    task_gateway: Option<Arc<dyn TaskGateway>>,
    /// The invoking session's environment, which locates the daemon.
    env: EnvSnapshot,
    container: Option<String>,
}

impl AttachCommand {
    pub fn new(
        target: AttachTarget,
        step: Option<String>,
        read_only: bool,
        annotations: Annotations,
        env: EnvSnapshot,
    ) -> Self {
        Self {
            target,
            step,
            read_only,
            annotations,
            host_output_policy: HostOutputPolicy::default(),
            task_name: None,
            task_gateway: None,
            env,
            container: None,
        }
    }

    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let target = AttachTarget::parse(&ctx.args.require(ARG_ID)?)
            .map_err(|error| CommandError::Other(error.to_string()))?;
        let mut command = Self::from_parts(ctx, target)?;
        command.task_gateway = ctx.gateway.clone();
        Ok(command)
    }

    pub fn from_task_input(ctx: &BuildContext, task: &str) -> Result<Self, CommandError> {
        let (target, task_name) = if task.starts_with("task_") {
            (
                AttachTarget::parse(task)
                    .map_err(|error| CommandError::Other(error.to_string()))?,
                None,
            )
        } else {
            (AttachTarget::Task(TaskId::new()), Some(task.to_owned()))
        };
        let mut command = Self::from_parts(ctx, target)?;
        command.task_name = task_name;
        command.task_gateway = ctx.gateway.clone();
        command.container = ctx.flags.string("container");
        Ok(command)
    }

    fn from_parts(ctx: &BuildContext, target: AttachTarget) -> Result<Self, CommandError> {
        validate_step_target(&target, ctx.flags.string(FLAG_STEP).as_deref())?;
        let annotations = parse_annotations(ctx.flags.strs(FLAG_ANNOTATION))
            .map_err(|error| CommandError::Other(format!("invalid --annotation: {error}")))?;
        let host_output_policy = crate::command::host_output::resolve_host_output_policy(
            &ctx.session.effective_config(),
        );
        Ok(Self::new(
            target,
            ctx.flags.string(FLAG_STEP),
            ctx.flags.bool(FLAG_READ_ONLY),
            annotations,
            ctx.session.env().clone(),
        )
        .with_policy(host_output_policy))
    }

    fn with_policy(mut self, policy: HostOutputPolicy) -> Self {
        self.host_output_policy = policy;
        self
    }

    pub fn target(&self) -> &AttachTarget {
        &self.target
    }

    pub fn step(&self) -> Option<&str> {
        self.step.as_deref()
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn annotations(&self) -> &Annotations {
        &self.annotations
    }
}

#[async_trait]
impl Command for AttachCommand {
    type Frontend = Box<dyn AttachCommandFrontend>;
    type Outcome = AttachOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let label = self
            .task_name
            .clone()
            .unwrap_or_else(|| format!("{:?}", self.target));
        let cancel = frontend.begin_resolve(&label);
        let result = async {
            validate_step_target(&self.target, self.step())?;
            if matches!(self.target, AttachTarget::Task(_)) && frontend.follows_run() {
                let gateway = self.gateway().await?;
                return self.follow_task(gateway, frontend.as_mut(), &cancel).await;
            }
            let paths = DataPaths::from_env(&self.env)?;
            let endpoint = discover(&paths.daemon())?.ok_or(CommandError::DaemonNotRunning)?;
            let record = match &self.target {
                AttachTarget::Task(id) => {
                    use super::squad::attach::{
                        resolve_task_terminal, AttachStartupPolicy, TaskAttachEnd,
                        TaskTerminalResolution,
                    };
                    let gateway = match self.task_gateway.clone() {
                        Some(gateway) => gateway,
                        None => super::squad::supervisor::DaemonResolver::from_env(&self.env)?
                            .gateway_for(crate::command::dispatch::catalogue::GatewayNeed::Running)
                            .await?
                            .ok_or(CommandError::DaemonNotRunning)?,
                    };
                    let policy = AttachStartupPolicy::default();
                    match resolve_task_terminal(
                        gateway,
                        self.task_name.as_deref().unwrap_or(id.as_str()),
                        self.step(),
                        self.container.as_deref(),
                        policy,
                        &cancel,
                        &mut |message| frontend.attach_status(message),
                    )
                    .await?
                    {
                        TaskTerminalResolution::Ready(record) => *record,
                        TaskTerminalResolution::End(end) => {
                            frontend.attach_status(crate::data::message::UserMessage {
                                level: if end == TaskAttachEnd::StartupTimedOut {
                                    crate::data::message::MessageLevel::Warning
                                } else {
                                    crate::data::message::MessageLevel::Info
                                },
                                text: end.message(policy),
                            });
                            return Ok(AttachOutcome {
                                terminal_id: None,
                                startup_end: Some(end),
                                exit_code: if end == TaskAttachEnd::StartupTimedOut {
                                    1
                                } else {
                                    0
                                },
                                detach_reason: DetachReason::User,
                            });
                        }
                    }
                }
                AttachTarget::Terminal(id) => {
                    let client = LocalClient::new(endpoint.address.clone())
                        .with_timeout(Duration::from_secs(10));
                    let path = format!("/v1/terminals/{id}");
                    let response = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(CommandError::Aborted),
                        response = client.send("GET", &path, None) => response?,
                    };
                    if response.status >= 400 {
                        return Err(CommandError::Other(format!(
                            "daemon returned HTTP {} resolving terminal",
                            response.status
                        )));
                    }
                    serde_json::from_value::<TerminalRecord>(response.body).map_err(|error| {
                        CommandError::Other(format!("invalid terminal record: {error}"))
                    })?
                }
                AttachTarget::Command(id) => {
                    let client = LocalClient::new(endpoint.address.clone())
                        .with_timeout(Duration::from_secs(10));
                    resolve_owner_terminal(&client, id.as_str(), self.step()).await?
                }
            };
            let terminal_id = record.id.clone();
            frontend.terminal_ready();
            let hangup = frontend.hangup();
            let options = TerminalClientOptions {
                annotations: self.annotations.clone(),
                actor: None,
                read_only: self.read_only,
                // A new attach always starts a fresh viewer: replay history.
                history: true,
            };
            let connect = TerminalStream::connect_local(&endpoint.address, &terminal_id, &options);
            let stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CommandError::Aborted),
                result = connect => result?,
            };
            if cancel.is_cancelled() {
                return Err(CommandError::Aborted);
            }
            let session = frontend.bind_terminal(
                AttachSlot::from_record("attach".into(), &record),
                stream,
                self.read_only,
                self.host_output_policy,
            )?;
            let (detach_reason, _) = wait_attach(cancel, hangup).await;
            // The viewer sends Detached and closes before its frontend or runtime
            // is torn down. Bound a dead peer's close handshake.
            let _ = tokio::time::timeout(Duration::from_secs(2), session).await;
            let exit_code = frontend.terminal_exit_code();
            Ok(AttachOutcome {
                terminal_id: Some(terminal_id),
                startup_end: None,
                exit_code,
                detach_reason,
            })
        }
        .await;
        frontend.end_attach();
        result
    }
}

async fn resolve_owner_terminal(
    client: &LocalClient,
    owner_id: &str,
    step: Option<&str>,
) -> Result<TerminalRecord, CommandError> {
    let mut records = Vec::new();
    let mut cursor = None;
    loop {
        let mut path = format!("/v1/terminals?owner_id={owner_id}");
        if let Some(cursor) = &cursor {
            path.push_str(&format!("&cursor={cursor}"));
        }
        let response = client.send("GET", &path, None).await?;
        if response.status >= 400 {
            return Err(CommandError::Other(format!(
                "daemon returned HTTP {} resolving terminal",
                response.status
            )));
        }
        let page: List<TerminalRecord> = serde_json::from_value(response.body)
            .map_err(|error| CommandError::Other(format!("invalid terminal list: {error}")))?;
        records.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let record = select_terminal(records, step)
        .ok_or_else(|| CommandError::Other(format!("no terminal is available for {owner_id}")))?;
    Ok(record)
}

fn validate_step_target(target: &AttachTarget, step: Option<&str>) -> Result<(), CommandError> {
    if matches!(target, AttachTarget::Terminal(_)) && step.is_some() {
        return Err(CommandError::Other(
            "--step applies to command and task targets".into(),
        ));
    }
    Ok(())
}

fn select_terminal(records: Vec<TerminalRecord>, step: Option<&str>) -> Option<TerminalRecord> {
    let mut candidates: Vec<_> = records
        .into_iter()
        .filter(|record| {
            step.is_none_or(|step| {
                record
                    .source
                    .as_ref()
                    .and_then(|source| source.step_name.as_deref())
                    == Some(step)
            })
        })
        .collect();
    let selected = candidates
        .iter()
        .position(|record| record.state == TerminalState::Open)
        .unwrap_or(0);
    (!candidates.is_empty()).then(|| candidates.remove(selected))
}

/// Frames sent at attach time. A read-only viewer never requests control and
/// never resizes the agent's PTY.
pub fn initial_client_frames(
    read_only: bool,
    size: Option<(u16, u16)>,
) -> Vec<TerminalClientFrame> {
    if read_only {
        return Vec::new();
    }
    let mut frames = vec![TerminalClientFrame::TakeControl];
    if let Some((cols, rows)) = size {
        frames.push(TerminalClientFrame::Resize { cols, rows });
    }
    frames
}

async fn wait_attach(cancel: CancellationToken, hangup: CancellationToken) -> (DetachReason, i32) {
    tokio::select! {
        _ = hangup.cancelled() => (DetachReason::Hangup, 0),
        _ = cancel.cancelled() => (DetachReason::User, 0),
    }
}
