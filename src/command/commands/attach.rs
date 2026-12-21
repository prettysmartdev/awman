//! `awman attach <terminal-id | command-id | task-id> [--step NAME]
//! [--read-only] [--annotation k=v]...` (WI 0141, generalized by WI 0180).
//!
//! The target resolves to a pinned run and its execution owner
//! (`attach::resolve`). A terminal target is terminal-only attach. A command
//! or task target is a workflow target: a frontend that presents several
//! windows (`follows_run`) follows the pinned run through every terminal it
//! opens, leader → workflow handoff included, and shows the run's published
//! workflow state; a single-window frontend (the CLI) attaches the one
//! terminal the selectors choose. The catalogue's task shortcut builds the same
//! command for a task target.
//!
//! The attaching process never owns the agent: detaching ends only the
//! viewer. Detach and abort/cancel are separate: nothing here sends a cancel
//! or a workflow control to the producer.

use async_trait::async_trait;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::command::commands::Command;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::data::config::env::EnvSnapshot;
use crate::data::fs::DataPaths;
use crate::data::ids::{TaskId, TerminalId};
use crate::data::message::UserMessageSink;
use crate::data::terminal::{
    parse_annotations, Annotations, AttachTarget, DetachReason, HostOutputPolicy,
    TerminalClientFrame, TerminalRecord,
};
use crate::engine::remote::local::{discover, LocalClient};
use crate::engine::remote::terminal_client::{TerminalClientOptions, TerminalStream};

use resolve::{
    resolve_run_terminal, CommandRunResolver, RunResolver, RunTerminalResolution, TerminalSelector,
};
pub use resolve::{AttachEnd, AttachStartupPolicy, WAITING_FOR_TERMINAL};

/// Flag and argument names in the catalogue (`catalogue::attach`).
pub const ARG_ID: &str = "id";
pub const FLAG_STEP: &str = "step";
pub const FLAG_READ_ONLY: &str = "read-only";
pub const FLAG_ANNOTATION: &str = "annotation";
pub const FLAG_CONTAINER: &str = "container";

mod follow;
pub mod resolve;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachViewState {
    Resolving,
    WaitingForTerminal,
    Live,
    BetweenTerminals,
    WorkflowStateMissing,
    DaemonUnreachable,
    Ended(AttachEnd),
}

impl AttachViewState {
    pub fn message(&self) -> String {
        match self {
            Self::Resolving | Self::WaitingForTerminal => WAITING_FOR_TERMINAL.into(),
            Self::Live => "Following this run.".into(),
            Self::BetweenTerminals => "Waiting for the next agent terminal…".into(),
            Self::WorkflowStateMissing => "No workflow state for this run yet.".into(),
            Self::DaemonUnreachable => "daemon not reachable — view frozen".into(),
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
    pub startup_end: Option<AttachEnd>,
    /// `0` after a normal detach; the agent's exit code when the terminal
    /// exited while attached.
    pub exit_code: i32,
    pub detach_reason: DetachReason,
    /// The TUI should connect to this running owner's presentation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_view: Option<crate::data::terminal::WorkflowOwnerView>,
}

/// What the frontend provides: raw terminal I/O and the hang-up signal.
/// Presentation only — the filter policy and grant rules are the command's.
#[async_trait]
pub trait AttachCommandFrontend: UserMessageSink + Send {
    /// A frontend that presents several windows follows a workflow target's
    /// pinned run through every terminal; others attach one terminal.
    fn follows_run(&self) -> bool {
        false
    }

    fn accepts_owner_view(&self) -> bool {
        false
    }

    fn attach_view_state(&mut self, state: AttachViewState) {
        self.attach_status(crate::data::message::UserMessage {
            level: crate::data::message::MessageLevel::Info,
            text: state.message(),
        });
    }

    fn publish_workflow(&mut self, _state: &crate::data::workflow_state::WorkflowState) {}
    fn clear_workflow(&mut self) {}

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
    /// The selector a task target was given (a name or `task_…`).
    selector: Option<String>,
    /// Resolves task targets; supplied by the builder (the scheduler's
    /// resolver). Command targets use the daemon's command routes.
    task_resolver: Option<Arc<dyn RunResolver>>,
    /// The invoking session's environment, which locates the daemon.
    env: EnvSnapshot,
    container: Option<String>,
    startup_policy: AttachStartupPolicy,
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
            selector: None,
            task_resolver: None,
            env,
            container: None,
            startup_policy: AttachStartupPolicy::default(),
        }
    }

    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let target = AttachTarget::parse(&ctx.args.require(ARG_ID)?)
            .map_err(|error| CommandError::Other(error.to_string()))?;
        let mut command = Self::from_parts(ctx, target)?;
        command.task_resolver = Some(task_resolver(ctx));
        Ok(command)
    }

    /// The task alias from the catalogue: a task name or a `task_…` id.
    pub fn from_task_input(ctx: &BuildContext, task: &str) -> Result<Self, CommandError> {
        let target = if task.starts_with("task_") {
            AttachTarget::parse(task).map_err(|error| CommandError::Other(error.to_string()))?
        } else {
            AttachTarget::Task(TaskId::new())
        };
        let mut command = Self::from_parts(ctx, target)?;
        command.selector = Some(task.to_owned());
        command.task_resolver = Some(task_resolver(ctx));
        command.container = ctx.flags.string(FLAG_CONTAINER);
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

    /// Use `resolver` for task targets (tests and embedders).
    pub fn with_task_resolver(mut self, resolver: Arc<dyn RunResolver>) -> Self {
        self.task_resolver = Some(resolver);
        self
    }

    /// Override the bounded startup wait (tests).
    pub fn with_startup_policy(mut self, policy: AttachStartupPolicy) -> Self {
        self.startup_policy = policy;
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

    /// The selector a resolver pins: the task name or the target id.
    fn selector(&self) -> String {
        if let Some(selector) = &self.selector {
            return selector.clone();
        }
        match &self.target {
            AttachTarget::Terminal(id) => id.to_string(),
            AttachTarget::Command(id) => id.to_string(),
            AttachTarget::Task(id) => id.to_string(),
        }
    }

    fn terminal_selector(&self) -> TerminalSelector {
        TerminalSelector::new(self.step.clone(), self.container.clone())
    }

    /// The resolver for a workflow (command or task) target.
    fn run_resolver(&self) -> Result<Arc<dyn RunResolver>, CommandError> {
        match &self.target {
            AttachTarget::Task(_) => self.task_resolver.clone().ok_or_else(|| {
                CommandError::Other("task targets need the daemon's task resolver".into())
            }),
            AttachTarget::Command(_) => {
                let paths = DataPaths::from_env(&self.env)?;
                let endpoint = discover(&paths.daemon())?.ok_or(CommandError::DaemonNotRunning)?;
                Ok(Arc::new(CommandRunResolver::new(
                    LocalClient::new(endpoint.address).with_timeout(Duration::from_secs(10)),
                )))
            }
            AttachTarget::Terminal(_) => Err(CommandError::Other(
                "a terminal target has no run to follow".into(),
            )),
        }
    }
}

/// The task resolver, built by the scheduler's command module.
fn task_resolver(ctx: &BuildContext) -> Arc<dyn RunResolver> {
    crate::command::commands::squad::run_resolver::TaskRunResolver::shared(
        ctx.gateway.clone(),
        ctx.session.env().clone(),
    )
}

#[async_trait]
impl Command for AttachCommand {
    type Frontend = Box<dyn AttachCommandFrontend>;
    type Outcome = AttachOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let label = self.selector();
        let cancel = frontend.begin_resolve(&label);
        let result = async {
            validate_step_target(&self.target, self.step())?;
            let workflow_target = !matches!(self.target, AttachTarget::Terminal(_));
            if workflow_target && frontend.follows_run() {
                let resolver = self.run_resolver()?;
                frontend.attach_view_state(AttachViewState::Resolving);
                let pinned = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(CommandError::Aborted),
                    pin = resolver.pin(&label) => pin,
                };
                match pinned {
                    Ok(pin) => {
                        if frontend.accepts_owner_view() && self.step.is_none() && self.container.is_none() {
                            if let Some((instance_id, tab_id)) = pin.instance_tab.clone() {
                                return Ok(AttachOutcome {
                                    terminal_id: None,
                                    startup_end: None,
                                    exit_code: 0,
                                    detach_reason: DetachReason::User,
                                    owner_view: Some(crate::data::terminal::WorkflowOwnerView {
                                        instance_id,
                                        tab_id,
                                        label: pin.label,
                                        read_only: self.read_only,
                                        annotations: self.annotations.clone(),
                                    }),
                                });
                            }
                        }
                        return self
                            .follow_run(resolver, pin, frontend.as_mut(), &cancel)
                            .await;
                    }
                    // A finished command keeps its terminal history: attach the
                    // terminal the selectors choose, as a single window does.
                    Err(resolve::ResolveError::NotLive(_))
                        if matches!(self.target, AttachTarget::Command(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let paths = DataPaths::from_env(&self.env)?;
            let endpoint = discover(&paths.daemon())?.ok_or(CommandError::DaemonNotRunning)?;
            let record = match &self.target {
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
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(CommandError::Aborted),
                        record = resolve_owner_terminal(&client, id.as_str(), self.step()) => record?,
                    }
                }
                AttachTarget::Task(_) => {
                    let policy = self.startup_policy;
                    match resolve_run_terminal(
                        self.run_resolver()?,
                        &label,
                        self.terminal_selector(),
                        policy,
                        &cancel,
                        &mut |message| frontend.attach_status(message),
                    )
                    .await?
                    {
                        RunTerminalResolution::Ready(record) => *record,
                        RunTerminalResolution::End(end) => {
                            frontend.attach_status(crate::data::message::UserMessage {
                                level: if end == AttachEnd::StartupTimedOut {
                                    crate::data::message::MessageLevel::Warning
                                } else {
                                    crate::data::message::MessageLevel::Info
                                },
                                text: end.message(policy),
                            });
                            return Ok(AttachOutcome {
                                terminal_id: None,
                                startup_end: Some(end),
                                exit_code: if end == AttachEnd::StartupTimedOut {
                                    1
                                } else {
                                    0
                                },
                                detach_reason: DetachReason::User,
                                owner_view: None,
                            });
                        }
                    }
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
            let mut session = tokio_util::task::AbortOnDropHandle::new(session);
            let (detach_reason, _) = wait_attach(cancel, hangup).await;
            // The viewer sends Detached and closes before its frontend or runtime
            // is torn down. Bound a dead peer's close handshake.
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut session).await;
            let exit_code = frontend.terminal_exit_code();
            Ok(AttachOutcome {
                terminal_id: Some(terminal_id),
                startup_end: None,
                exit_code,
                detach_reason,
                owner_view: None,
            })
        }
        .await;
        frontend.end_attach();
        result
    }
}

fn validate_step_target(target: &AttachTarget, step: Option<&str>) -> Result<(), CommandError> {
    if matches!(target, AttachTarget::Terminal(_)) && step.is_some() {
        return Err(CommandError::Other(
            "--step applies to command and task targets".into(),
        ));
    }
    Ok(())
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

/// Single-window command attach: the selected step's open terminal, else
/// the owner's first terminal (its history). A command id the daemon has no
/// terminals for runs in a local process and is unreachable.
async fn resolve_owner_terminal(
    client: &LocalClient,
    owner_id: &str,
    step: Option<&str>,
) -> Result<TerminalRecord, CommandError> {
    let records = resolve::list_owner_terminals(client, owner_id).await?;
    if records.is_empty() {
        let known = client
            .send("GET", &format!("/v1/worker/commands/{owner_id}"), None)
            .await
            .is_ok_and(|response| response.status < 400);
        if !known {
            return Err(resolve::owner_unreachable(
                owner_id,
                resolve::LOCAL_OWNER_REASON,
            ));
        }
    }
    select_terminal(records, step)
        .ok_or_else(|| CommandError::Other(format!("no terminal is available for {owner_id}")))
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
        .position(|record| record.state == crate::data::terminal::TerminalState::Open)
        .unwrap_or(0);
    (!candidates.is_empty()).then(|| candidates.remove(selected))
}
