//! The command-owned feeds a tab's presenter consumes (WI 0142 Part A §5,
//! design D9): `TabCommandFeeds` (formerly `frontend::tui::tabs::TabSharedState`,
//! re-exported there under its old name), `ContainerSlotEvent`,
//! `ContainerSlotIo`, `ContainerLifecycle`, `SharedWorkflowPresentation`,
//! `AgentSignals`, the yolo/status/dashboard/ACP feeds and `TabFeeds` (the
//! per-tab consumer bundle).
//!
//! Layer 2: these carry channel ends and shared handles, so they are not wire
//! data; `data::instance_snapshot` holds their projections. The producer
//! ([`super::frontend::InstanceCommandFrontend`]) writes them on the command
//! thread; a presenting frontend (the TUI `Tab`) drains them on its own thread.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::command::dispatch::CommandOutcome;
use crate::command::error::CommandError;
use crate::data::dialog::{DialogRequest, DialogResponse};
use crate::data::launch_metadata::{LaunchId, LaunchMetadata};
use crate::data::message::{UserMessage, UserMessageSink};
use crate::data::program_status::EffectiveStatus;
use crate::data::workflow_state::WorkflowState;
use crate::engine::acp::{PermissionRequest, SessionUpdate};
use crate::engine::agent_runtime::execution::StuckEvent;
use crate::engine::git::GitDiffSummary;
use tokio_util::sync::CancellationToken;

pub use crate::data::instance_snapshot::{
    StatusLine, StatusLine as StatusLogEntry, StepViewStatus, WorkflowStepKind, WorkflowStepView,
    WorkflowViewState, YoloState,
};

/// Shared diff summary written by a tab's background git poll and read by
/// the presenter (sidebar, status-bar `+X -Y`).
pub type SharedGitDiffSummary = Arc<Mutex<Option<GitDiffSummary>>>;

/// Workflow identity and its presentation metadata are published together.
/// A command owns one handle; reset replaces it instead of clearing a live
/// producer's fields. Scroll offsets and dialog input remain on the UI thread.
#[derive(Clone, Default)]
pub struct SharedWorkflowPresentation(Arc<Mutex<WorkflowPresentation>>);

#[derive(Clone, Default)]
pub struct WorkflowPresentation {
    pub view: Option<WorkflowViewState>,
    pub invocation_id: Option<uuid::Uuid>,
    pub context_path: Option<std::path::PathBuf>,
    pub worktree_path: Option<std::path::PathBuf>,
}

impl SharedWorkflowPresentation {
    pub fn snapshot(&self) -> WorkflowPresentation {
        self.0.lock().map(|state| state.clone()).unwrap_or_default()
    }

    pub fn update_view(&self, update: impl FnOnce(&mut Option<WorkflowViewState>)) {
        if let Ok(mut state) = self.0.lock() {
            update(&mut state.view);
        }
    }

    pub fn publish_remote(&self, invocation_id: uuid::Uuid, view: WorkflowViewState) {
        if let Ok(mut state) = self.0.lock() {
            if state.invocation_id != Some(invocation_id) {
                state.context_path = None;
                state.worktree_path = None;
            }
            state.invocation_id = Some(invocation_id);
            state.view = Some(view);
        }
    }

    pub fn set_context_path(&self, path: Option<std::path::PathBuf>) {
        if let Ok(mut state) = self.0.lock() {
            state.context_path = path;
        }
    }

    pub fn set_worktree_path(&self, path: Option<std::path::PathBuf>) {
        if let Ok(mut state) = self.0.lock() {
            state.worktree_path = path;
        }
    }
}

/// The latest `agents status` frame, rendered as a `Table` widget.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentsDashboardData {
    pub overview: crate::command::commands::agents::AgentsOverview,
    /// True while a `--watch` loop is refreshing this slot; drives the
    /// footer ("Refreshing every 2s" vs. the collection time).
    pub watching: bool,
}

/// Cross-thread shared dashboard slot. `agents status` writes here; the TUI
/// renderer reads it to display a `Table` widget.
pub type SharedAgentsDashboard = Arc<Mutex<Option<AgentsDashboardData>>>;

/// Cross-thread shared yolo-countdown state. The engine ticks it every 100ms
/// while a yolo countdown is active; the renderer reads it to display the
/// "Auto-advancing in Ns" non-modal overlay.
pub type SharedYoloState = Arc<Mutex<Option<YoloState>>>;

/// Shared flag: TUI event loop sets this to `true` when the user presses
/// Esc during a yolo countdown. `yolo_countdown_tick` checks it and
/// returns `Cancel` when set, then resets the flag.
pub type SharedYoloCancelFlag = Arc<AtomicBool>;

/// What the engine-facing frontend needs to know about the tab to apply
/// active-tab suppression: when the user last typed or scrolled, and the
/// agent's latest reported status. Frontends hold no policy; the engine acts
/// on every report it receives, and this only lets the TUI hold back the
/// *dialog* until the user has stopped interacting.
#[derive(Clone, Default)]
pub struct AgentSignals(Arc<Mutex<AgentSignalsInner>>);

#[derive(Default)]
struct AgentSignalsInner {
    last_user_input: Option<Instant>,
    last_user_step: Option<String>,
    status: Option<EffectiveStatus>,
    step_status: std::collections::HashMap<String, Option<EffectiveStatus>>,
    /// The command asked the App to close its report-opened board: the
    /// agent resumed (`working` / clear) before the user touched it.
    dismiss_report_dialog: bool,
}

impl AgentSignals {
    /// Record a key press or scroll on this tab.
    pub fn touch_user(&self) {
        self.touch_user_for_step(None);
    }

    /// Record activity in the slot the person is actually viewing. `None`
    /// denotes a sequential slot, whose workflow step is named by the engine.
    pub fn touch_user_for_step(&self, step_name: Option<&str>) {
        if let Ok(mut g) = self.0.lock() {
            g.last_user_input = Some(Instant::now());
            g.last_user_step = step_name.map(str::to_owned);
        }
    }

    pub fn last_user_step(&self) -> Option<String> {
        self.0.lock().ok().and_then(|g| g.last_user_step.clone())
    }

    pub fn user_active_within_step(&self, window: std::time::Duration, step_name: &str) -> bool {
        self.0.lock().is_ok_and(|g| {
            g.last_user_input.is_some_and(|t| t.elapsed() < window)
                && g.last_user_step
                    .as_deref()
                    .is_none_or(|focused| focused == step_name)
        })
    }

    pub fn set_status(&self, status: Option<EffectiveStatus>) {
        if let Ok(mut g) = self.0.lock() {
            g.status = status;
        }
    }

    pub fn status(&self) -> Option<EffectiveStatus> {
        self.0.lock().ok().and_then(|g| g.status.clone())
    }

    /// The engine's latest report for one workflow step. The outer option
    /// distinguishes an explicit clear from a step that has not reported.
    pub fn step_status(&self, step_name: &str) -> Option<Option<EffectiveStatus>> {
        self.0.lock().ok()?.step_status.get(step_name).cloned()
    }

    pub fn set_step_status(&self, step_name: &str, status: Option<EffectiveStatus>) {
        if let Ok(mut g) = self.0.lock() {
            g.step_status.insert(step_name.to_owned(), status);
        }
    }

    /// When the user last typed or scrolled on this tab (dialog keys count).
    pub fn last_user_input(&self) -> Option<Instant> {
        self.0.lock().ok().and_then(|g| g.last_user_input)
    }

    /// Ask the App to close this tab's report-opened workflow board (shown
    /// or still queued) and answer it `Dismissed`.
    pub fn request_report_dialog_dismiss(&self) {
        if let Ok(mut g) = self.0.lock() {
            g.dismiss_report_dialog = true;
        }
    }

    /// Take a pending [`Self::request_report_dialog_dismiss`].
    pub fn take_report_dialog_dismiss(&self) -> bool {
        self.0
            .lock()
            .map(|mut g| std::mem::take(&mut g.dismiss_report_dialog))
            .unwrap_or(false)
    }
}

/// Shared TUI context for `agents status`. The event loop refreshes this on
/// every tick so the watch loop always sees live tab data.
pub type SharedTuiContext = Arc<Mutex<crate::command::commands::agents::AgentsTuiContext>>;

/// Upper bound on the rendered ACP update history kept per slot. Once full,
/// the oldest entry is dropped as new ones arrive — a plain ring buffer.
/// There is no raw terminal scrollback to fall back on for an ACP window, so
/// this cap is the only backstop against unbounded growth.
pub const ACP_HISTORY_LIMIT: usize = 2000;

/// The producer half of an ACP (Agent Client Protocol) agent window.
///
/// Unlike a stdio slot there is no raw terminal byte stream and no vt100
/// grid: the agent speaks structured [`SessionUpdate`] frames, which are kept
/// here as a bounded history. A pending permission request is parked here
/// while its modal is open.
///
/// The feed is shared (`Arc<Mutex<…>>`, see [`SharedAcpFeed`]) between the
/// producer and every view presenting the slot, which reads the history to
/// draw the window on its next frame. No producer exists yet: TUI ACP launches
/// render update summaries as status lines (docs/03 "ACP in the TUI"), and
/// this window is the presentation half of the dedicated view still to come.
/// Per-view navigation (the list scroll offset) is presenter state and lives
/// with each view, never here, so two views of one slot scroll independently
/// (WI 0142 D9).
#[derive(Debug, Default)]
pub struct AcpFeed {
    /// Rendered update history, oldest first. Bounded to [`ACP_HISTORY_LIMIT`]
    /// entries (a ring buffer).
    pub history: std::collections::VecDeque<SessionUpdate>,
    /// The permission request currently awaiting a user decision, if any. Set
    /// when the modal opens and cleared when it resolves.
    pub pending_permission: Option<PermissionRequest>,
}

impl AcpFeed {
    /// Append an update, enforcing the [`ACP_HISTORY_LIMIT`] ring-buffer cap.
    pub fn push_update(&mut self, update: SessionUpdate) {
        self.history.push_back(update);
        while self.history.len() > ACP_HISTORY_LIMIT {
            self.history.pop_front();
        }
    }
}

/// Cross-thread handle to an ACP window's [`AcpFeed`], held by the presenting
/// slot (UI thread) and, once one exists, its producer (engine task).
pub type SharedAcpFeed = Arc<Mutex<AcpFeed>>;

/// Former names of [`AcpFeed`] / [`SharedAcpFeed`], kept for existing callers.
pub type AcpSlotState = AcpFeed;
pub type SharedAcpState = SharedAcpFeed;

/// The agent window's PTY size `(cols, rows)` for one tab, as its presenting
/// frontend last reported it (D8: the frontend chooses the size; the engine
/// never knows its layout). The instance keeps one per tab and hands a clone
/// to every command it runs there, so each later launch — sequential,
/// parallel, attach — starts at the presenter's current size rather than a
/// size the engine process guessed from its own terminal.
#[derive(Debug, Clone)]
pub struct SharedPtySize(Arc<Mutex<(u16, u16)>>);

impl SharedPtySize {
    /// The size used until a presenter reports one.
    pub const DEFAULT: (u16, u16) = (80, 24);

    pub fn new(size: (u16, u16)) -> Self {
        Self(Arc::new(Mutex::new(size)))
    }

    pub fn get(&self) -> (u16, u16) {
        match self.0.lock() {
            Ok(size) => *size,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub fn set(&self, size: (u16, u16)) {
        match self.0.lock() {
            Ok(mut current) => *current = size,
            Err(poisoned) => *poisoned.into_inner() = size,
        }
    }
}

impl Default for SharedPtySize {
    fn default() -> Self {
        Self::new(Self::DEFAULT)
    }
}

/// Bytes a terminal bridge may queue ahead of its slot's consumer. A bridge
/// that reaches it stops reading its terminal stream until the consumer
/// drains, so a stalled viewer is resynchronised by the hub's own
/// lag-and-snapshot path instead of buffering everything it missed.
pub const SLOT_OUTPUT_BUDGET: usize = 1024 * 1024;

#[derive(Default)]
struct SlotOutputQueue {
    bytes: std::sync::atomic::AtomicUsize,
    drained: tokio::sync::Notify,
}

/// The consumer end of a slot's output. Byte-accounted when it came from
/// [`slot_output_channel`]; a plain receiver converts unaccounted.
pub struct SlotOutputRx {
    rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    queue: Option<Arc<SlotOutputQueue>>,
}

impl From<tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>> for SlotOutputRx {
    fn from(rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>) -> Self {
        Self { rx, queue: None }
    }
}

impl SlotOutputRx {
    fn consumed(&self, bytes: &[u8]) {
        if let Some(queue) = &self.queue {
            queue
                .bytes
                .fetch_sub(bytes.len(), std::sync::atomic::Ordering::AcqRel);
            queue.drained.notify_one();
        }
    }

    /// Bytes queued and not yet received (0 for an unaccounted channel).
    pub fn queued(&self) -> usize {
        self.queue.as_ref().map_or(0, |queue| {
            queue.bytes.load(std::sync::atomic::Ordering::Acquire)
        })
    }

    pub fn try_recv(&mut self) -> Result<Vec<u8>, tokio::sync::mpsc::error::TryRecvError> {
        let bytes = self.rx.try_recv()?;
        self.consumed(&bytes);
        Ok(bytes)
    }

    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        let bytes = self.rx.recv().await?;
        self.consumed(&bytes);
        Some(bytes)
    }

    pub fn blocking_recv(&mut self) -> Option<Vec<u8>> {
        let bytes = self.rx.blocking_recv()?;
        self.consumed(&bytes);
        Some(bytes)
    }

    /// A plain receiver for a lower layer (the terminal hub bridge). An
    /// accounted channel is drained by a forwarder so its sender's budget
    /// keeps moving; an unaccounted one is returned as is.
    pub fn into_unbounded(mut self) -> tokio::sync::mpsc::UnboundedReceiver<Vec<u8>> {
        if self.queue.is_none() {
            return self.rx;
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    while let Some(bytes) = self.recv().await {
                        if tx.send(bytes).is_err() {
                            return;
                        }
                    }
                });
            }
            Err(_) => {
                let _ = std::thread::Builder::new()
                    .name("awman-slot-forward".into())
                    .spawn(move || {
                        while let Some(bytes) = self.blocking_recv() {
                            if tx.send(bytes).is_err() {
                                return;
                            }
                        }
                    });
            }
        }
        rx
    }
}

/// The producer end of a byte-accounted slot output.
#[derive(Clone)]
pub struct SlotOutputTx {
    tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    queue: Arc<SlotOutputQueue>,
}

impl SlotOutputTx {
    /// Queue `bytes`. Never refuses for capacity: callers that can apply
    /// backpressure check [`Self::over_budget`] before reading more.
    pub fn send(&self, bytes: Vec<u8>) -> Result<(), tokio::sync::mpsc::error::SendError<Vec<u8>>> {
        let len = bytes.len();
        self.queue
            .bytes
            .fetch_add(len, std::sync::atomic::Ordering::AcqRel);
        self.tx.send(bytes).inspect_err(|_| {
            self.queue
                .bytes
                .fetch_sub(len, std::sync::atomic::Ordering::AcqRel);
        })
    }

    /// Bytes sent and not yet received.
    pub fn queued(&self) -> usize {
        self.queue.bytes.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn over_budget(&self) -> bool {
        self.queued() >= SLOT_OUTPUT_BUDGET
    }

    /// Resolves once the queue is below [`SLOT_OUTPUT_BUDGET`] (or the
    /// consumer is gone). Cancel-safe.
    pub async fn drained(&self) {
        while self.over_budget() && !self.tx.is_closed() {
            tokio::select! {
                _ = self.queue.drained.notified() => {}
                _ = self.tx.closed() => return,
            }
        }
    }
}

/// A byte-accounted slot output channel (see [`SLOT_OUTPUT_BUDGET`]).
pub fn slot_output_channel() -> (SlotOutputTx, SlotOutputRx) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let queue = Arc::new(SlotOutputQueue::default());
    (
        SlotOutputTx {
            tx,
            queue: queue.clone(),
        },
        SlotOutputRx {
            rx,
            queue: Some(queue),
        },
    )
}

pub struct ContainerSlotIo {
    pub stdout_rx: SlotOutputRx,
    pub stdin_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    pub resize_tx: tokio::sync::mpsc::UnboundedSender<(u16, u16)>,
}

/// Lifecycle event published by the command's frontend (engine thread) and
/// drained by every consumer of the command's agent windows: the local TUI
/// `Tab`, the daemon's `TabRelay`, and — re-emitted from the relay's deltas —
/// a remote presenter (WI-0096 §12). Kept in a shared queue rather than
/// mutating `Tab` directly because the frontend runs on the engine's tokio
/// task while `Tab` lives on the TUI thread.
///
/// This queue is the authoritative launch/status projection (WI 0113): every
/// launch event carries the complete [`LaunchMetadata`] its command resolved,
/// and every per-launch follow-up quotes the [`LaunchId`] it belongs to. A
/// consumer applies them in order and drops an update whose launch is not
/// the slot's current one; it never fills a missing fact from an earlier
/// launch, its own configuration or a default.
pub enum ContainerSlotEvent {
    /// Replace the sequential backbone's identity, metadata and all of its
    /// I/O at once.
    SequentialLaunched {
        launch: LaunchMetadata,
        io: ContainerSlotIo,
    },
    /// The facts of a launch whose I/O is already bound: the command's first
    /// (submit-time) slot, described once the command resolved what it runs.
    /// Apply only to the slot whose launch is `launch.launch_id`.
    LaunchDescribed {
        launch: LaunchMetadata,
    },
    SequentialRunning {
        launch_id: LaunchId,
        container_name: String,
    },
    SequentialExited {
        launch_id: LaunchId,
        exit_code: i32,
    },
    /// The command will run nothing more in the backbone window showing
    /// `launch_id` (an attach or run follower hands the tab to the target
    /// terminals it binds). Every consumer removes that window, with no
    /// summary; a backbone showing another launch is left alone.
    SequentialRetired {
        launch_id: LaunchId,
    },
    EngineAttached {
        launch_id: LaunchId,
        requests:
            Option<tokio::sync::mpsc::UnboundedSender<crate::engine::workflow::EngineRequest>>,
        stuck: Option<tokio::sync::broadcast::Receiver<StuckEvent>>,
    },
    /// An asynchronous attach waiter may finish after the same step was
    /// reattached; `launch_id` names the attach it belongs to.
    AttachedExited {
        step_name: String,
        launch_id: LaunchId,
    },
    /// A parallel group is starting: the sequential "backbone" slot (the
    /// command-level container plumbing that sequential steps reuse) goes
    /// dormant while the group's per-step slots take over the display.
    GroupStarted,
    /// A step's own slot opened (parallel launch, dequeued step, retry,
    /// attach). The slot is keyed by `launch.facts.step`, which producers
    /// always set.
    Launched {
        launch: LaunchMetadata,
        io: Option<ContainerSlotIo>,
    },
    /// The engine learned the step's actual container name (published right
    /// after launch). Drives per-slot stats polling and the stats title.
    ContainerName {
        step_name: String,
        launch_id: LaunchId,
        container_name: String,
    },
    /// A container exited — evict its slot with no grey summary bar.
    /// `launch_id: None` is the command removing the step's slot whatever
    /// launch it shows (a re-attach, a run follower dropping a terminal);
    /// `Some` evicts only that launch.
    Exited {
        step_name: String,
        launch_id: Option<LaunchId>,
    },
    /// A parallel agent's reported status for its own container strip.
    Reported {
        step_name: String,
        launch_id: LaunchId,
        status: Option<crate::data::program_status::EffectiveStatus>,
    },
    /// A container's stuck timer fired (yolo off).
    Stuck {
        step_name: String,
        launch_id: LaunchId,
    },
    /// A stuck container recovered.
    Unstuck {
        step_name: String,
        launch_id: LaunchId,
    },
    /// Why a parallel slot's countdown runs (drives the dialog wording).
    CountdownKind {
        step_name: String,
        launch_id: LaunchId,
        kind: crate::engine::workflow::actions::CountdownKind,
    },
    /// A container's yolo countdown started. `cancel_flag` is the same
    /// `Arc` the engine-side frontend checks each tick — stashed on the slot
    /// so the TUI event loop can request cancellation (Esc on the per-slot
    /// countdown modal) without a lookup back into the engine thread.
    YoloStarted {
        step_name: String,
        launch_id: LaunchId,
        cancel_flag: SharedYoloCancelFlag,
    },
    /// A per-second countdown update for a slot's yolo timer, mirroring the
    /// sequential path's `yolo_countdown_tick`. Drives both the minimized-bar
    /// countdown text and the per-slot modal shown when the slot is focused.
    YoloTick {
        step_name: String,
        launch_id: LaunchId,
        remaining_secs: u64,
    },
    /// A container's yolo countdown ended (cancelled, expired, or advanced).
    YoloFinished {
        step_name: String,
        launch_id: LaunchId,
    },
    /// The whole group drained; clear any remaining group slots and restore
    /// the dormant sequential backbone.
    GroupFinished,
}

impl ContainerSlotEvent {
    /// The launch a per-launch event belongs to; `None` for the group-wide
    /// events. Consumers compare it with the slot's current launch.
    pub fn launch_id(&self) -> Option<LaunchId> {
        match self {
            Self::SequentialLaunched { launch, .. }
            | Self::LaunchDescribed { launch }
            | Self::Launched { launch, .. } => Some(launch.launch_id),
            Self::SequentialRunning { launch_id, .. }
            | Self::SequentialExited { launch_id, .. }
            | Self::SequentialRetired { launch_id }
            | Self::EngineAttached { launch_id, .. }
            | Self::AttachedExited { launch_id, .. }
            | Self::ContainerName { launch_id, .. }
            | Self::Reported { launch_id, .. }
            | Self::Stuck { launch_id, .. }
            | Self::Unstuck { launch_id, .. }
            | Self::CountdownKind { launch_id, .. }
            | Self::YoloStarted { launch_id, .. }
            | Self::YoloTick { launch_id, .. }
            | Self::YoloFinished { launch_id, .. } => Some(*launch_id),
            Self::Exited { launch_id, .. } => *launch_id,
            Self::GroupStarted | Self::GroupFinished => None,
        }
    }
}

/// Shared queue of [`ContainerSlotEvent`]s. Mirrors the other `SharedXxx`
/// slots: the workflow frontend pushes, the event loop drains.
pub type SharedContainerSlotEvents = Arc<Mutex<std::collections::VecDeque<ContainerSlotEvent>>>;

/// Ordered container transitions for one command. A proxy keeps the launch id
/// it was given, so late Running/Exited callbacks cannot relabel a newer slot.
#[derive(Clone)]
pub struct ContainerLifecycle {
    pub events: SharedContainerSlotEvents,
    launch_id: LaunchId,
}

impl Default for ContainerLifecycle {
    fn default() -> Self {
        Self {
            events: Arc::new(Mutex::new(std::collections::VecDeque::new())),
            launch_id: LaunchId::new(),
        }
    }
}

impl ContainerLifecycle {
    /// The sequential launch now bound to the backbone.
    pub fn launch_id(&self) -> LaunchId {
        self.launch_id
    }

    pub fn push(&self, event: ContainerSlotEvent) {
        if let Ok(mut queue) = self.events.lock() {
            queue.push_back(event);
        }
    }

    /// Replace the backbone with `launch`: its identity, metadata and I/O in
    /// one event, so no consumer ever pairs new I/O with old metadata.
    pub fn launch(&mut self, launch: LaunchMetadata, io: ContainerSlotIo) {
        self.launch_id = launch.launch_id;
        self.push(ContainerSlotEvent::SequentialLaunched { launch, io });
    }

    /// Describe the backbone's current launch, whose I/O is already bound.
    /// Facts for any other launch are ignored.
    pub fn describe(&self, launch: LaunchMetadata) {
        if launch.launch_id == self.launch_id {
            self.push(ContainerSlotEvent::LaunchDescribed { launch });
        }
    }

    /// Adopt the daemon's identity for the already-bound first slot.
    pub(crate) fn bind_launch(&mut self, launch: LaunchMetadata) {
        self.launch_id = launch.launch_id;
        self.describe(launch);
    }

    pub fn running(&self, container_name: String) {
        self.push(ContainerSlotEvent::SequentialRunning {
            launch_id: self.launch_id,
            container_name,
        });
    }

    pub fn exited(&self, exit_code: i32) {
        self.push(ContainerSlotEvent::SequentialExited {
            launch_id: self.launch_id,
            exit_code,
        });
    }

    /// Retire the backbone's current launch: its window is removed by every
    /// consumer. Used when a command hands the tab to other windows instead
    /// of running anything in the slot it was submitted with.
    pub fn retire(&self) {
        self.push(ContainerSlotEvent::SequentialRetired {
            launch_id: self.launch_id,
        });
    }

    pub fn attach_engine(&self, handles: crate::engine::workflow::frontend::EngineHandles) {
        if handles.step.is_none() {
            self.push(ContainerSlotEvent::EngineAttached {
                launch_id: self.launch_id,
                requests: handles.requests,
                // Subscribe now so events before the next UI tick are retained.
                stuck: handles.stuck.map(|sender| sender.subscribe()),
            });
        }
    }
}

/// Command-owned workflow and container lifecycles, plus independent feeds
/// (formerly `TabSharedState`; the TUI re-exports it under that name).
/// Reset replaces producer handles, isolating the next command from late writes.
#[derive(Clone)]
pub struct TabCommandFeeds {
    pub command_bytes: super::output::CommandBytes,
    pub attach_status: Arc<Mutex<Option<UserMessage>>>,
    pub workflow: SharedWorkflowPresentation,
    pub container: ContainerLifecycle,
    pub yolo_state: SharedYoloState,
    pub yolo_cancel_flag: SharedYoloCancelFlag,
    pub status_log: SharedStatusLog,
    pub agents_dashboard: SharedAgentsDashboard,
    pub tui_context_shared: SharedTuiContext,
    pub signals: AgentSignals,
    pub command_cancel: tokio_util::sync::CancellationToken,
}

impl TabCommandFeeds {
    pub fn new() -> Self {
        Self {
            command_bytes: Default::default(),
            attach_status: Default::default(),
            workflow: SharedWorkflowPresentation::default(),
            container: ContainerLifecycle::default(),
            yolo_state: Arc::new(Mutex::new(None)),
            yolo_cancel_flag: Arc::new(AtomicBool::new(false)),
            status_log: Arc::new(Mutex::new(Vec::new())),
            agents_dashboard: Arc::new(Mutex::new(None)),
            tui_context_shared: Arc::new(Mutex::new(
                crate::command::commands::agents::AgentsTuiContext::default(),
            )),
            signals: AgentSignals::default(),
            command_cancel: tokio_util::sync::CancellationToken::new(),
        }
    }

    pub fn reset_for_new_command(&mut self) {
        self.command_cancel.cancel();
        let context = self.tui_context_shared.clone();
        let signals = self.signals.clone();
        *self = Self::new();
        self.tui_context_shared = context;
        signals.set_status(None);
        self.signals = signals;
    }

    /// Detaching drops command-owned presentation feeds while retaining the
    /// tab's log and dashboard. Old publishers keep disconnected handles.
    pub fn detach(&mut self) {
        self.command_cancel.cancel();
        self.command_cancel = tokio_util::sync::CancellationToken::new();
        self.attach_status = Default::default();
        self.workflow = SharedWorkflowPresentation::default();
        self.container = ContainerLifecycle::default();
        self.yolo_state = Arc::new(Mutex::new(None));
        self.yolo_cancel_flag = Arc::new(AtomicBool::new(false));
    }
}

impl Default for TabCommandFeeds {
    fn default() -> Self {
        Self::new()
    }
}

/// The consumer ends of one command's channels, held by the presenting tab
/// (the TUI `Tab`, local backend) or by a daemon-side relay. Channel types are
/// exactly the ones `Tab` held before the WI 0142 split.
pub struct TabFeeds {
    pub command_result_rx: std::sync::mpsc::Receiver<Result<CommandOutcome, CommandError>>,
    pub dialog_request_rx: std::sync::mpsc::Receiver<DialogRequest>,
    pub dialog_response_tx: std::sync::mpsc::Sender<DialogResponse>,
}

// ─── Status log ───────────────────────────────────────────────────────────

/// The tab's status log: the command appends, the presenter draws.
pub type SharedStatusLog = Arc<Mutex<Vec<StatusLine>>>;

/// [`UserMessageSink`] that appends to a [`SharedStatusLog`]. Formerly
/// `frontend::tui::user_message::TuiUserMessageSink` (re-exported there).
#[derive(Clone)]
pub struct StatusLogSink {
    output: Option<super::output::CommandBytes>,
    log: SharedStatusLog,
    wake: Option<Arc<tokio::sync::Notify>>,
}

impl StatusLogSink {
    pub fn new(log: SharedStatusLog) -> Self {
        Self {
            log,
            wake: None,
            output: None,
        }
    }
    pub fn with_wake(mut self, wake: Arc<tokio::sync::Notify>) -> Self {
        self.wake = Some(wake);
        self
    }
}

impl StatusLogSink {
    pub fn with_output(mut self, output: super::output::CommandBytes) -> Self {
        self.output = Some(output);
        self
    }
}

impl UserMessageSink for StatusLogSink {
    fn write_message(&mut self, msg: UserMessage) {
        if let Some(output) = &self.output {
            output.message(&msg);
        }
        if let Ok(mut log) = self.log.lock() {
            log.push(StatusLine {
                level: msg.level,
                text: msg.text,
            });
        }
        if let Some(wake) = &self.wake {
            wake.notify_one();
        }
    }

    fn replay_queued(&mut self) {
        // Messages are appended immediately; nothing is queued.
    }
}

// ─── Squad attach ─────────────────────────────────────────────────────────

/// Cancellation state shared by a squad tab and its command frontend: the
/// tab's root token and the token of the attach session now running. Holds no
/// UI state (formerly `frontend::tui::squad_attach::SquadAttachSession`).
pub struct SquadAttachSession {
    root_cancel: CancellationToken,
    current: Mutex<Option<(u64, String, CancellationToken)>>,
    generation: std::sync::atomic::AtomicU64,
}

impl SquadAttachSession {
    pub fn new(root_cancel: CancellationToken) -> Self {
        Self {
            root_cancel,
            current: Mutex::new(None),
            generation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn begin(&self, task: &str) -> CancellationToken {
        let cancel = self.root_cancel.child_token();
        self.begin_command(task, cancel.clone());
        cancel
    }

    pub fn begin_command(&self, task: &str, cancel: CancellationToken) -> u64 {
        let id = self
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut current = self.current.lock().expect("attach session lock");
        if let Some((_, _, previous)) = current.take() {
            previous.cancel();
        }
        *current = Some((id, task.to_string(), cancel));
        id
    }

    /// An older command may finish after a new one starts. It owns only its
    /// generation, never whatever session happens to be current now.
    pub fn end_if_current(&self, id: u64) {
        let mut current = self.current.lock().expect("attach session lock");
        if current
            .as_ref()
            .is_some_and(|(current_id, _, _)| *current_id == id)
        {
            if let Some((_, _, cancel)) = current.take() {
                cancel.cancel();
            }
        }
    }

    pub fn end(&self) -> Option<String> {
        let current = self.current.lock().ok()?.take();
        current.map(|(_, task, cancel)| {
            cancel.cancel();
            task
        })
    }

    pub fn task(&self) -> Option<String> {
        self.current
            .lock()
            .ok()
            .and_then(|current| current.as_ref().map(|(_, task, _)| task.clone()))
    }

    pub fn current_generation(&self) -> Option<u64> {
        self.current.lock().ok()?.as_ref().map(|(id, _, _)| *id)
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.current_generation() == Some(generation)
    }
}

/// A command owns only this generation. Cleanup also runs when dispatch
/// fails before entering the command, or its future/frontend is dropped.
pub struct AttachSessionLease {
    session: Arc<SquadAttachSession>,
    id: u64,
}
impl AttachSessionLease {
    pub fn adopt(session: Arc<SquadAttachSession>, id: u64) -> Self {
        Self { session, id }
    }
    pub fn begin(session: Arc<SquadAttachSession>, task: &str, cancel: CancellationToken) -> Self {
        let id = session.begin_command(task, cancel);
        Self { session, id }
    }
}
impl Drop for AttachSessionLease {
    fn drop(&mut self) {
        self.session.end_if_current(self.id);
    }
}

/// What a squad tab hands the command it runs: the attach session and the
/// daemon-reachable flag its card grid maintains.
#[derive(Clone)]
pub struct SharedSquadAttach {
    pub session: Arc<SquadAttachSession>,
    pub daemon_reachable: Arc<AtomicBool>,
    pub generation: Option<u64>,
}

// ─── Workflow view projection ─────────────────────────────────────────────

/// Project a Layer 0 [`WorkflowState`] (a squad or remote run) into the
/// overview's [`WorkflowViewState`]. Pure data conversion; formerly in
/// `frontend::tui::workflow_view` (re-exported there).
pub fn workflow_state_to_view_state(state: &WorkflowState) -> WorkflowViewState {
    let mut steps: Vec<WorkflowStepView> = Vec::new();

    for ps in &state.setup_step_states {
        steps.push(WorkflowStepView {
            name: ps.description.clone(),
            status: StepViewStatus::of_phase_step_status(&ps.status),
            agent: None,
            model: None,
            depends_on: Vec::new(),
            kind: WorkflowStepKind::Setup,
        });
    }

    for info in &state.steps {
        let status = state
            .step_states
            .get(&info.name)
            .map(StepViewStatus::of_step_state)
            .unwrap_or(StepViewStatus::Pending);
        steps.push(WorkflowStepView {
            name: info.name.clone(),
            status,
            agent: info.agent.clone(),
            model: info.model.clone(),
            depends_on: info.depends_on.clone(),
            kind: WorkflowStepKind::Agent,
        });
    }

    for ps in &state.teardown_step_states {
        steps.push(WorkflowStepView {
            name: ps.description.clone(),
            status: StepViewStatus::of_phase_step_status(&ps.status),
            agent: None,
            model: None,
            depends_on: Vec::new(),
            kind: WorkflowStepKind::Teardown,
        });
    }

    let current_step = state.current_step_index.and_then(|idx| {
        let setup_len = state.setup_step_states.len();
        state
            .steps
            .get(idx)
            .map(|s| s.name.clone())
            .or_else(|| steps.get(idx + setup_len).map(|s| s.name.clone()))
    });

    WorkflowViewState {
        steps,
        current_step,
        max_concurrent: None,
        reported: Default::default(),
    }
}
