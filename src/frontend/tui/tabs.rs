//! Per-tab state.
//!
//! WI 0142 split (`aspec/work-items/0142` §5): this module keeps the Layer 3
//! view of a tab — rendering, scroll, mouse, vt100 parsers and slot layout.
//! The command-owned feeds it drains (`TabSharedState`, `ContainerSlotEvent`,
//! `ContainerLifecycle`, …) live in Layer 2 (`command::instance::feeds`) and the
//! pure phase/view types in Layer 0 (`data::instance_snapshot`); both are
//! re-exported here under their established names.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ratatui::layout::Rect;

use crate::command::dispatch::CommandOutcome;
use crate::command::error::CommandError;
use crate::command::git_summary::GitSummaryPoller;
use crate::data::launch_metadata::{LaunchId, LaunchMetadata};
use crate::data::program_status::EffectiveStatus;
use crate::data::session::{Session, SessionId};
use crate::engine::agent_runtime::execution::{AgentStats, StuckEvent};
use crate::frontend::tui::dialogs::{DialogRequest, DialogResponse};
use crate::frontend::tui::git_sidebar::GitSidebarState;

pub use crate::command::instance::feeds::{
    AgentSignals, AgentsDashboardData, ContainerLifecycle, ContainerSlotEvent, ContainerSlotIo,
    SharedAgentsDashboard, SharedContainerSlotEvents, SharedGitDiffSummary, SharedTuiContext,
    SharedWorkflowPresentation, SharedYoloCancelFlag, SharedYoloState,
    TabCommandFeeds as TabSharedState, WorkflowPresentation,
};
pub use crate::data::instance_snapshot::{
    ContainerWindowState, ExecutionPhase, LastContainerSummary, StepViewStatus, WorkflowStepKind,
    WorkflowStepView, WorkflowViewState, YoloState,
};

mod container_slots;
mod git_poll;
#[cfg(test)]
mod history_replay_tests;
mod labels;
mod overlay_lifecycle;

/// Which instance a tab view presents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabHost {
    /// This TUI's own instance: the tab and its command are ours, and
    /// dropping the view cancels the command.
    #[default]
    Own,
    /// A standalone secondary view of another frontend's instance.
    View,
    /// A tab the shared daemon instance opened and this TUI only presents.
    /// Its command belongs to that instance: dropping the view never
    /// cancels it; only an explicit close or abort does.
    Shared,
}

/// Workflow Overview display mode.
///
/// The overview defaults to `Minimized`: exactly one 3-row box per topological
/// stage, so it never costs the execution window more than 3 rows. A stage
/// with a single step draws that step's normal box; a parallel stage draws a
/// `N steps…` summary box in the stage's aggregate status colour.
///
/// `Maximized` draws every step of every stage as its own box — full name,
/// agent/model label, status colour, nothing rolled up. It grows into the
/// space the frame can spare between the tab bar and the command box, ahead of
/// the execution window and the container status bars — but it never displaces
/// a maximized container PTY, which keeps its own share of the body.
///
/// Toggled with `Ctrl-O` ("overview"), independently of the container PTY's
/// own `Ctrl-M` min/max ([`ContainerWindowState`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkflowOverviewState {
    #[default]
    Minimized,
    Maximized,
}

impl WorkflowOverviewState {
    pub fn toggle(self) -> Self {
        match self {
            Self::Minimized => Self::Maximized,
            Self::Maximized => Self::Minimized,
        }
    }

    pub fn is_maximized(self) -> bool {
        matches!(self, Self::Maximized)
    }
}

/// Mouse text selection.
///
/// Coordinates are stored in window cell space (0-based against the window
/// the selection started in — the maximized container's vt100 grid or the
/// execution window's inner area), not raw terminal coords. The renderer
/// publishes `Tab::container_inner_area` / `Tab::exec_inner_area` so
/// `handle_mouse_event` can subtract the window's screen offset before
/// recording these.
#[derive(Debug, Clone)]
pub struct TextSelection {
    pub start_col: u16,
    pub start_row: u16,
    pub end_col: u16,
    pub end_row: u16,
    /// Snapshot of the window's text grid at selection-start time. Each cell
    /// is the printable contents of that position (or `" "` for empties), so
    /// the copied text reflects what the user *saw* when they started the
    /// drag, not the window's current values (which mutate with live output).
    pub snapshot: Vec<Vec<String>>,
}

/// Live container observations, populated while a containerized command runs.
///
/// What the launch *is* (agent, runtime, transport, step) is not here: it is
/// the Layer 2 published [`LaunchMetadata`] held on [`ContainerSlot::launch`].
#[derive(Debug, Clone)]
pub struct ContainerInfo {
    pub container_name: String,
    pub start_time: Instant,
    pub latest_stats: Option<AgentStats>,
    /// History of `(cpu_percent, memory_mb)` samples for averaging in the
    /// post-exit summary bar.
    pub stats_history: Vec<(f64, f64)>,
}

impl ContainerInfo {
    /// Record one stats sample of this slot's own container. A sample is
    /// dropped while the launch has not published its container name, and
    /// when it names another container (a sample that raced a relaunch).
    pub fn record_stats(&mut self, stats: AgentStats) {
        if self.container_name.is_empty() || self.container_name != stats.name {
            return;
        }
        self.stats_history
            .push((stats.cpu_percent, stats.memory_mb));
        self.latest_stats = Some(stats);
    }
}

/// One running container. This is THE container representation — a plain
/// containerized command (`chat`, `exec prompt`) is simply a tab with one
/// slot, and a parallel workflow group is a tab with N of them (WI-0096).
///
/// Each slot owns its own PTY parser, terminal-mode flags, stats, and I/O
/// channels. The slot at `Tab::focused_slot_idx` renders maximized; the
/// others render as stacked minimized status bars.
pub struct ContainerSlot {
    /// The launch this slot currently shows, exactly as Layer 2 published it
    /// (`SequentialLaunched`, `Launched`, `LaunchDescribed`, or the submitted
    /// command's first launch). Its `launch_id` is the identity every
    /// launch-scoped update is checked against; its facts are what the frame
    /// presenter formats. The TUI never fills a gap in it.
    pub launch: LaunchMetadata,
    /// Routing key for step-keyed updates: the parallel/attach step this slot
    /// was opened for, or empty for the sequential backbone. Presentation of
    /// the step comes from `launch.facts.step`, never from this key.
    pub step_name: String,
    pub vt100_parser: vt100::Parser,
    pub region_scroll: crate::frontend::tui::region_scroll::RegionScrollEmulator,
    /// Alternate-screen stripping state carried across output chunks, so a
    /// switch split by a frame boundary is still recognised.
    pub(crate) alt_stripper: AltScreenStripper,
    pub container_info: Option<ContainerInfo>,
    pub container_stdout_rx: Option<crate::command::instance::feeds::SlotOutputRx>,
    pub container_stdin_tx: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    pub container_claim_tx: Option<tokio::sync::watch::Sender<Option<(u16, u16)>>>,
    pub container_resize_tx: Option<tokio::sync::mpsc::UnboundedSender<(u16, u16)>>,
    /// Whether the agent has requested the alternate screen buffer. Tracked
    /// here (not via the vt100 parser) because `drain_container_output`
    /// strips alternate-screen sequences before the parser sees them.
    pub agent_alt_screen: bool,
    /// Whether the agent has enabled "alternate scroll" mode (DECSET 1007),
    /// tracked from the raw PTY output for the same reason.
    pub agent_alternate_scroll: bool,
    pub stuck: bool,
    /// The agent's own reported status (OSC 7501), or `None` when it does not
    /// report or has cleared its records. Presentation only: the engine decides
    /// what a report means.
    pub program_status: Option<EffectiveStatus>,
    /// When this slot last received output, for the "working · silent Nm" note.
    pub last_output_at: Instant,
    /// Why this slot's yolo countdown runs (parallel groups).
    pub countdown_kind: crate::engine::workflow::actions::CountdownKind,
    pub yolo_mode: bool,
    pub yolo_state: SharedYoloState,
    pub yolo_cancel_flag: SharedYoloCancelFlag,
    /// The user dismissed this slot's countdown (Esc or Ctrl-W). Its dialog
    /// stays closed until Layer 2 ends the countdown or starts a new one.
    pub yolo_dismissed: bool,
    pub stuck_rx: Option<tokio::sync::broadcast::Receiver<StuckEvent>>,
}

impl ContainerSlot {
    /// Install one launch's channels as a unit; input and resize must target
    /// the same execution that supplies this slot's output.
    pub fn bind_io(&mut self, io: ContainerSlotIo) {
        self.alt_stripper = AltScreenStripper::default();
        self.container_stdout_rx = Some(io.stdout_rx);
        self.container_stdin_tx = Some(io.stdin_tx);
        self.container_resize_tx = Some(io.resize_tx);
        self.container_claim_tx = io.claim_tx;
    }

    /// Only lifecycle transitions assign runtime identity. Stats are observations
    /// and never supply a container name for input or later polling.
    pub fn set_runtime_name(&mut self, container_name: String) {
        if let Some(info) = self.container_info.as_mut() {
            if info.container_name != container_name {
                // Observations of any other container never count toward
                // this one's summary averages.
                info.stats_history.clear();
            }
            info.container_name = container_name;
            info.latest_stats = None;
        }
    }

    /// Create a fresh slot for a newly-published launch. The PTY parser
    /// starts at 80x24 and is sized to the real overlay dimensions as soon
    /// as they are known; live I/O channels are attached by the caller.
    /// `step_name` is the routing key (empty for the sequential backbone).
    pub fn new(step_name: String, launch: LaunchMetadata, scrollback: usize) -> Self {
        Self {
            launch,
            step_name,
            vt100_parser: vt100::Parser::new(24, 80, scrollback),
            region_scroll: crate::frontend::tui::region_scroll::RegionScrollEmulator::new(),
            alt_stripper: AltScreenStripper::default(),
            container_info: Some(ContainerInfo {
                container_name: String::new(),
                start_time: Instant::now(),
                latest_stats: None,
                stats_history: Vec::new(),
            }),
            container_stdout_rx: None,
            container_stdin_tx: None,
            container_resize_tx: None,
            container_claim_tx: None,
            agent_alt_screen: false,
            agent_alternate_scroll: false,
            stuck: false,
            program_status: None,
            last_output_at: Instant::now(),
            countdown_kind: Default::default(),
            yolo_mode: false,
            yolo_state: Arc::new(Mutex::new(None)),
            yolo_cancel_flag: Arc::new(AtomicBool::new(false)),
            yolo_dismissed: false,
            stuck_rx: None,
        }
    }

    /// The launch this slot shows.
    pub fn launch_id(&self) -> LaunchId {
        self.launch.launch_id
    }

    /// Apply a later description of the launch this slot already shows
    /// (`LaunchDescribed`). Defensive identity check only: a description of
    /// any other launch is dropped and `false` returned. The new facts replace
    /// the slot's facts as a whole; nothing from before is kept.
    pub fn describe(&mut self, launch: LaunchMetadata) -> bool {
        if launch.launch_id != self.launch.launch_id {
            return false;
        }
        self.launch = launch;
        true
    }

    /// Elapsed run time for the minimized bar.
    pub fn elapsed_secs(&self) -> u64 {
        self.container_info
            .as_ref()
            .map(|i| i.start_time.elapsed().as_secs())
            .unwrap_or(0)
    }
}

/// Tab state — one per open tab.
pub struct Tab {
    /// Presentation width reserved for the project strip. Used by resize
    /// shortcuts that only receive a tab, never to choose execution roots.
    pub project_strip_width: u16,
    /// Identity of the manager-owned session backing this tab. The session
    /// snapshot below remains the pre-F-22 view data; WI 0114 moves that view
    /// state out of Tab without changing ownership again.
    pub session_id: SessionId,
    pub session: Session,
    pub(crate) git_summary: GitSummaryPoller,
    /// Derived from `SessionState::current_command` by
    /// [`Tab::refresh_from_session`] each tick. Never assigned directly:
    /// whatever starts or ends a command records that on the session, and this
    /// follows.
    pub execution_phase: ExecutionPhase,
    /// Derived from `SessionState::current_workflow` each tick — the live run's
    /// summary, mirrored by `WorkflowEngine::persist`.
    pub current_workflow: Option<crate::data::workflow_state::WorkflowSummary>,
    /// Derived from `SessionState::current_container` each tick.
    pub current_container: Option<crate::data::session::AgentHandle>,

    pub container_window_state: ContainerWindowState,
    /// How many lines from the bottom to skip in the focused slot's vt100
    /// scrollback when the container is Maximized. 0 = follow live output.
    pub container_scroll_offset: usize,
    /// Summary of the last container session, shown in a dashed-border bar
    /// below the exec window after the container exits.
    pub last_container_summary: Option<LastContainerSummary>,
    /// Inner content rect of the container overlay, refreshed each frame by
    /// the renderer. Used by the mouse handler to translate raw terminal
    /// coords into vt100 cell coords.
    pub container_inner_area: Option<Rect>,
    /// Whether the container overlay has been drawn at least once this
    /// session. Set by the renderer when it draws the maximized overlay;
    /// cleared at command start. When the agent exits before any frame was
    /// drawn (fast-failing launch), `close_container_overlay` dumps the
    /// captured terminal contents to the status log instead of silently
    /// discarding them.
    pub container_rendered: bool,
    /// Inner content rect of the execution window, refreshed each frame by
    /// the renderer while the container overlay is not Maximized. Used by
    /// the mouse handler to translate raw terminal coords into execution
    /// window cell coords when starting a text selection there.
    pub exec_inner_area: Option<Rect>,
    /// Visible text grid of the execution window, refreshed each frame by
    /// the renderer while the container overlay is not Maximized. Cloned
    /// into `TextSelection::snapshot` at selection-start so the copied text
    /// reflects what the user saw (the window content shifts as new
    /// status-log lines arrive).
    pub exec_window_grid: Vec<Vec<String>>,
    /// Cross-thread slots shared with the command thread (see
    /// [`TabSharedState`]). Handed to the `TuiCommandFrontend` as one
    /// bundle when a command is spawned into this tab.
    pub shared: TabSharedState,
    pub status_log_collapsed: bool,
    pub scroll_offset: usize,
    pub workflow_overview_scroll_offset: usize,
    pub workflow_overview_hscroll_offset: usize,
    pub workflow_overview_hscroll_follow: bool,
    /// Whether the Workflow Overview shows one box per stage (the default) or
    /// every parallel step of every stage. Toggled with `Ctrl-O`, independently
    /// of the container PTY's `Ctrl-M` min/max.
    pub workflow_overview_state: WorkflowOverviewState,
    pub last_overview_rect: Option<Rect>,
    pub last_overview_hlayout: Option<crate::frontend::tui::workflow_view::HorizontalLayout>,
    /// Last remote workflow invocation rendered on this tab.
    pub last_workflow_invocation_id: Option<uuid::Uuid>,
    pub mouse_selection: Option<TextSelection>,
    /// Which instance this view presents (see [`TabHost`]).
    ///
    /// Remoteness is *not* a field here: it is a property of the session
    /// (`SessionType::Remote`), read through it (WI 0114 F-22).
    pub host: TabHost,
    /// The engine's id for a [`TabHost::Shared`] tab.
    pub engine_tab_id: Option<crate::data::ids::TabId>,
    /// False for a tab no route may close; `close_refusal` says why.
    pub closable: bool,
    pub close_refusal: Option<String>,
    /// False for a tab whose command its owner supplies: the command box
    /// does not submit into it.
    pub submittable: bool,
    /// The engine's close grace countdown for this tab, when one runs.
    pub closing: Option<crate::data::instance_snapshot::TabClosingWire>,
    /// The countdown generation the user hid with Esc in this TUI.
    pub closing_hidden: Option<u64>,
    /// Whether the tab polls its working tree for a git diff summary.
    pub watch_git: bool,
    /// The work-queue lease this tab runs (WI 0143), set when a picked item
    /// opens it. Closing the tab mid-run asks what to do with the lease.
    pub lease: Option<crate::frontend::tui::queue::TabLease>,
    /// Replaces the directory name in the tab bar (picked items show
    /// "title · server").
    pub label_override: Option<String>,
    /// Stable body label supplied by the tab's owner, including while a
    /// command runs in the tab. Ordinary workflow tabs leave it unset.
    pub subcommand_label_override: Option<String>,
    /// The attach viewer this tab hosts (WI 0180 §9), set when `attach` is
    /// submitted and cleared when it ends or is detached. Neutral: any
    /// workflow or terminal target.
    pub viewer: Option<crate::frontend::tui::viewer::ViewerSession>,
    pub(crate) owner_view_request: Option<crate::data::terminal::WorkflowOwnerView>,
    pub output_lines: Vec<String>,
    pub stuck: bool,
    pub yolo_mode: bool,
    /// Requests to the command's workflow engine. Survives container changes
    /// so Ctrl-W remains available while the workflow waits for final review.
    pub engine_tx:
        Option<tokio::sync::mpsc::UnboundedSender<crate::engine::workflow::EngineRequest>>,

    // ── Container slots ──────────────────────────────────────────────────
    /// The tab's running containers. A plain containerized command is one
    /// slot; a parallel workflow group is N of them. Empty while nothing
    /// containerized is running. The slot at `focused_slot_idx` renders
    /// maximized; the others render as stacked minimized status bars.
    pub container_slots: Vec<ContainerSlot>,
    /// Index into `container_slots` of the Maximized (focused) slot. Cycled
    /// by Ctrl-S. Always `0` with a single slot.
    pub focused_slot_idx: usize,
    /// The sequential "backbone" slot(s), stashed while a parallel workflow
    /// group runs. Sequential steps reuse the command-level stdout channel,
    /// so the slot holding its receiver must stay alive across the group
    /// and is restored when the group finishes. Non-empty exactly while a
    /// parallel group is active.
    pub dormant_slots: Vec<ContainerSlot>,
    /// The user dismissed the tab's sequential countdown (Esc or Ctrl-W).
    /// Its dialog stays closed until that countdown ends.
    pub yolo_dismissed: bool,
    /// The countdown that dismissal hid, as last shown. A countdown that is
    /// not this one (another kind or step, or more time left than it had)
    /// shows even when this view never saw the dismissed one end — e.g. a
    /// remote viewer that reconnected into the next countdown.
    pub yolo_dismissed_state: Option<crate::data::instance_snapshot::YoloState>,
    /// Set after a mid-workflow container exit closes the window: PTY bytes
    /// that were still in flight from the dead container must not re-open it
    /// via `drain_container_output`'s auto-open branch. Cleared when the next
    /// container launches (new command, step transition, or a fresh
    /// `Running { container_name }` report).
    pub suppress_container_auto_open: bool,

    // ── Async command plumbing ───────────────────────────────────────────
    /// Receives the command outcome once the spawned task finishes.
    pub command_result_rx: Option<std::sync::mpsc::Receiver<Result<CommandOutcome, CommandError>>>,
    /// Event loop polls for dialog requests from the command thread.
    pub dialog_request_rx: Option<std::sync::mpsc::Receiver<DialogRequest>>,
    /// Event loop sends dialog responses back to the command thread.
    pub dialog_response_tx: Option<std::sync::mpsc::Sender<DialogResponse>>,

    // ── Git sidebar ──────────────────────────────────────────────────────
    /// Whether the git sidebar is open. Toggled by Ctrl-G.
    pub git_sidebar_state: GitSidebarState,
    /// The agent-window PTY size last reported to the instance for this tab
    /// (`App::report_pty_sizes`), so a size is reported once per change.
    pub reported_pty_size: Option<(u16, u16)>,
    /// Shared diff summary written by the background poll task and read by the
    /// renderer for the sidebar and the status-bar `+X -Y` summary.
    pub git_diff_summary: SharedGitDiffSummary,
    /// Handle to the background poll task, aborted on `Drop`.
    git_poll_handle: Option<tokio::task::JoinHandle<()>>,
    /// Cancellation token for the current poll task; triggered before a
    /// restart (worktree change) and on `Drop`.
    git_poll_cancel: Option<tokio_util::sync::CancellationToken>,
    /// The directory the poll task is currently watching. Compared against the
    /// desired root each tick so the task restarts when the worktree changes.
    git_poll_root: Option<std::path::PathBuf>,
}

impl Drop for Tab {
    fn drop(&mut self) {
        // A shared tab's command belongs to the shared instance: dropping
        // this view (quit, connection loss) must never cancel it.
        if self.host == TabHost::Own {
            self.shared.command_cancel.cancel();
        }
        // Stop the background git poll task so it doesn't outlive the tab.
        if let Some(cancel) = self.git_poll_cancel.take() {
            cancel.cancel();
        }
        if let Some(handle) = self.git_poll_handle.take() {
            handle.abort();
        }
    }
}

impl Tab {
    /// Why this tab refuses to close, when it does: the same neutral rule
    /// the engine applies (`data::instance_snapshot::close_rule`).
    pub fn close_refusal_text(&self) -> Option<String> {
        crate::data::instance_snapshot::close_rule(self.closable, self.close_refusal.as_deref())
            .err()
            .map(|refusal| refusal.to_string())
    }

    /// The close grace countdown to show, unless the user hid it here.
    pub fn shown_closing(&self) -> Option<&crate::data::instance_snapshot::TabClosingWire> {
        self.closing
            .as_ref()
            .filter(|closing| self.closing_hidden != Some(closing.generation))
    }

    pub(crate) fn active_workflow_context_path(&self) -> Option<std::path::PathBuf> {
        if !matches!(self.execution_phase, ExecutionPhase::Running { .. }) {
            return None;
        }
        self.shared.workflow.snapshot().context_path
    }

    /// Apply a manual one-column scroll while the overview overflows, and
    /// detach follow mode. The next render clamps the requested offset, and
    /// re-attaches follow once the view is scrolled all the way right with
    /// the running stage in view (see `hscroll_follow_reattaches`).
    pub(crate) fn scroll_workflow_overview_horizontal(&mut self, right: bool) {
        if !self
            .last_overview_hlayout
            .is_some_and(|layout| layout.overflows())
        {
            return;
        }
        self.workflow_overview_hscroll_offset = if right {
            self.workflow_overview_hscroll_offset.saturating_add(1)
        } else {
            self.workflow_overview_hscroll_offset.saturating_sub(1)
        };
        self.workflow_overview_hscroll_follow = false;
    }

    pub fn new(session: Session) -> Self {
        Self::new_with_git_summary(session, GitSummaryPoller::default())
    }

    pub fn new_with_git_summary(session: Session, git_summary: GitSummaryPoller) -> Self {
        let git_root = session.git_root().to_path_buf();
        let mut tab = Self::new_inner(session, git_summary);
        // Start polling against the session git root. Once a worktree is
        // created, `refresh_git_poll` (called each tick) restarts the task
        // pointed at the worktree path.
        tab.start_git_poll(git_root);
        tab
    }

    /// The view of a directory tab the instance opened. The tab presents the
    /// feeds the instance runs its commands with; the instance's startup run
    /// is returned for `App::bind_startup` to bind.
    pub fn from_opened(
        opened: crate::command::instance::OpenedTab,
    ) -> (Self, crate::command::instance::StartupRun) {
        let crate::command::instance::OpenedTab {
            session,
            git_summary,
            feeds,
            startup,
        } = opened;
        let mut tab = Self::new_with_git_summary(session, git_summary);
        tab.shared = feeds;
        (tab, startup)
    }

    /// The view of a tab the shared instance opened on its own. The view
    /// presents the engine's feeds and facts (label, close rule, close
    /// grace) exactly as an ordinary tab presents its own instance's; the
    /// engine's running command is returned for `App::bind_startup`.
    pub fn from_engine(
        engine: crate::command::instance::backend::EngineTab,
    ) -> (Self, crate::command::instance::StartupRun) {
        let crate::command::instance::backend::EngineTab { opened, facts } = engine;
        let (mut tab, startup) = Self::from_opened(opened);
        tab.host = TabHost::Shared;
        tab.engine_tab_id = Some(facts.tab_id.clone());
        tab.apply_engine_facts(&facts);
        (tab, startup)
    }

    /// Adopt the engine's current facts about this tab.
    pub fn apply_engine_facts(
        &mut self,
        facts: &crate::command::instance::backend::EngineTabFacts,
    ) {
        if !facts.label.is_empty() {
            self.label_override = Some(facts.label.clone());
        }
        self.closable = facts.closable;
        self.close_refusal = facts.close_refusal.clone();
        self.submittable = facts.submittable;
        self.closing = facts.closing.clone();
    }

    /// A tab pinned in place: no route closes it (`refusal` says why), it
    /// shows `label`, and it watches no working tree. Commands still run in
    /// it through the ordinary submit path.
    pub fn new_pinned(session: Session, label: String, refusal: String) -> Self {
        let mut tab = Self::new_inner(session, GitSummaryPoller::default());
        tab.label_override = Some(label);
        tab.closable = false;
        tab.close_refusal = Some(refusal);
        tab.watch_git = false;
        tab
    }

    /// The tab's cross-thread slots, cloned for the command thread that is
    /// about to run against this tab.
    pub fn shared(&self) -> TabSharedState {
        self.shared.clone()
    }

    /// Adopt the manager-owned session's in-flight state as this tab's view,
    /// once per tick (decision Q3, WI 0114 F-22).
    ///
    /// Everything derived here is written by Layer 2 (`Dispatch::run_command`)
    /// or Layer 1 (`WorkflowEngine::persist`), never by the tab. The tab keeps
    /// the derived values as plain fields rather than re-deriving them in
    /// every renderer, because rendering happens many times per tick and this
    /// runs once.
    /// Adopt a terminal phase this tab observed, so the frame being drawn is
    /// already right.
    ///
    /// A view update only. Layer 2 has recorded the same outcome on the
    /// session before the result reaches this tab, and
    /// `refresh_from_session` re-derives `execution_phase` from there on the
    /// next tick — including for a command that panicked, which
    /// `Dispatch`'s own guard records (decision Q3, WI 0114 F-22). The tab
    /// writes nothing back.
    pub(crate) fn record_terminal_phase(&mut self, phase: ExecutionPhase) {
        self.execution_phase = phase;
    }

    pub fn refresh_from_session(&mut self, session: &Session) {
        self.session = session.clone();
        self.execution_phase = ExecutionPhase::of_session_state(session.state());
        self.current_workflow = session.state().current_workflow.clone();
        self.current_container = session.state().current_container.clone();
    }

    /// Shared field initialisation for [`Tab::new`] and [`Tab::new_pinned`].
    /// Starts **no** poll and spawns nothing; the caller decides whether a git
    /// poll runs (normal tab) or not (pinned tab).
    fn new_inner(session: Session, git_summary: GitSummaryPoller) -> Self {
        Self {
            project_strip_width: 0,
            session_id: session.id(),
            session,
            git_summary,
            execution_phase: ExecutionPhase::Idle,
            current_workflow: None,
            current_container: None,
            container_window_state: ContainerWindowState::Hidden,
            container_scroll_offset: 0,
            last_container_summary: None,
            container_inner_area: None,
            container_rendered: false,
            exec_inner_area: None,
            exec_window_grid: Vec::new(),
            shared: TabSharedState::new(),
            status_log_collapsed: false,
            scroll_offset: 0,
            workflow_overview_scroll_offset: 0,
            workflow_overview_hscroll_offset: 0,
            workflow_overview_hscroll_follow: true,
            workflow_overview_state: WorkflowOverviewState::Minimized,
            last_overview_rect: None,
            last_overview_hlayout: None,
            last_workflow_invocation_id: None,
            mouse_selection: None,
            host: TabHost::Own,
            engine_tab_id: None,
            closable: true,
            close_refusal: None,
            submittable: true,
            closing: None,
            closing_hidden: None,
            watch_git: true,
            lease: None,
            label_override: None,
            subcommand_label_override: None,
            viewer: None,
            owner_view_request: None,
            output_lines: Vec::new(),
            stuck: false,
            yolo_mode: false,
            engine_tx: None,
            container_slots: Vec::new(),
            focused_slot_idx: 0,
            dormant_slots: Vec::new(),
            yolo_dismissed: false,
            yolo_dismissed_state: None,
            suppress_container_auto_open: false,
            command_result_rx: None,
            dialog_request_rx: None,
            dialog_response_tx: None,
            git_sidebar_state: GitSidebarState::Closed,
            reported_pty_size: None,
            git_diff_summary: Arc::new(Mutex::new(None)),
            git_poll_handle: None,
            git_poll_cancel: None,
            git_poll_root: None,
        }
    }
}

/// Truncate a string to at most `max` characters; if longer, replace the
/// trailing characters with `…`.
fn truncate_with_ellipsis(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let trunc: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}\u{2026}", trunc)
    } else {
        s.to_string()
    }
}

/// Format an elapsed-seconds count as a short human duration:
/// `"42s"` < 60s, `"7m"` < 1h, `"2h 15m"` otherwise.
pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{}h {}m", h, m)
    }
}

/// The TUI's standard colour for an agent-reported (OSC 7501) state:
/// working is the running blue, done and idle green, blocked the "needs you"
/// yellow, error red. Every surface that colours a reporting agent — the tab,
/// the container window border and the minimized container bars — uses this.
pub fn program_state_color(
    state: crate::data::program_status::ProgramState,
) -> ratatui::style::Color {
    use crate::data::program_status::ProgramState;
    use ratatui::style::Color;
    match state {
        ProgramState::Working => Color::Blue,
        ProgramState::Done | ProgramState::Idle => Color::Green,
        ProgramState::Blocked => Color::Yellow,
        ProgramState::Error => Color::Red,
    }
}

/// Tab color based on execution state.
pub fn tab_color(tab: &Tab) -> ratatui::style::Color {
    use ratatui::style::Color;
    // Yolo countdown in progress: alternate yellow/magenta each second so
    // background tabs flash visibly.
    if let Ok(guard) = tab.shared.yolo_state.lock() {
        if let Some(ref state) = *guard {
            return if state.remaining_secs % 2 == 0 {
                Color::Yellow
            } else {
                Color::Magenta
            };
        }
    }
    // A reporting agent is coloured by what it reported, in the TUI's usual
    // meanings: working is the running blue, done and idle green, blocked the
    // "needs you" yellow, error red. Reporting agents never get the
    // silence-based stuck colouring; a silent agent keeps the colours below.
    match tab.program_status().map(|s| s.state) {
        Some(state) => return program_state_color(state),
        None if tab.stuck => return Color::Yellow,
        None => {}
    }
    // A fixed tab kind wins over execution-phase colouring and yields to the
    // stuck / yolo indicators above, which are transient run signals.
    if tab.session.session_type().is_remote() {
        return Color::Magenta;
    }
    match &tab.execution_phase {
        ExecutionPhase::Error { .. } => Color::Red,
        ExecutionPhase::Running { .. } => {
            if tab.container_window_state != ContainerWindowState::Hidden {
                // A visible agent window is green whatever its transport; a
                // reported status already won above.
                Color::Green
            } else {
                Color::Blue
            }
        }
        ExecutionPhase::Idle | ExecutionPhase::Done { .. } => Color::DarkGray,
    }
}

/// Execution window border color based on phase and focus. The agent
/// window's transport plays no part in it.
pub fn window_border_color(phase: &ExecutionPhase, focused: bool) -> ratatui::style::Color {
    use ratatui::style::Color;
    match phase {
        ExecutionPhase::Error { .. } => Color::Red,
        ExecutionPhase::Running { .. } => {
            if focused {
                Color::Blue
            } else {
                Color::Gray
            }
        }
        ExecutionPhase::Done { .. } => {
            if focused {
                Color::Green
            } else {
                Color::Gray
            }
        }
        ExecutionPhase::Idle => Color::DarkGray,
    }
}

/// Phase label shown in the execution window border.
///
/// Glyphs and text mirror old awman exactly:
/// - Idle → `" awman "`
/// - Running → `" ● running: {cmd} "`  (U+25CF)
/// - Done (exit 0) → `" ✓ done: {cmd} "`  (U+2713)
/// - Done (non-zero exit) → `" ✗ error: {cmd} (exit N) "`  (U+2717)
/// - Error → `" ✗ error: {cmd} "`
pub fn phase_label(phase: &ExecutionPhase) -> String {
    match phase {
        ExecutionPhase::Idle => " awman ".to_string(),
        ExecutionPhase::Running { command } => format!(" \u{25cf} running: {command} "),
        ExecutionPhase::Done { command, exit_code } if *exit_code == 0 => {
            format!(" \u{2713} done: {command} ")
        }
        ExecutionPhase::Done { command, exit_code } => {
            format!(" \u{2717} error: {command} (exit {exit_code}) ")
        }
        ExecutionPhase::Error { command, .. } => format!(" \u{2717} error: {command} "),
    }
}

/// Compute the width of each tab in the tab bar.
///
/// Dynamic sizing:
/// - **Natural**: the widest "untruncated content" across all tabs (project
///   name title vs. subcommand body) plus 2 cells for the borders, with a
///   minimum of 20 (double the old minimum). Tabs grow as wide as needed
///   to fit their content.
/// - **Budget**: when all tabs fit within the area width at their natural
///   size, use the natural size. When they don't fit, shrink to share the
///   full width equally (`area_width / n`).
///
/// Tabs never shrink below 12 cells (enough for a truncated label + ellipsis).
pub fn compute_tab_bar_width(num_tabs: usize, area_width: u16, max_natural_content: u16) -> u16 {
    if num_tabs == 0 || area_width == 0 {
        return 0;
    }
    let n = num_tabs as u16;
    let min_tab_width: u16 = 20;
    let natural = (max_natural_content + 2).max(min_tab_width);
    let total_natural = natural.saturating_mul(n);
    if total_natural <= area_width {
        natural
    } else {
        (area_width / n).max(12)
    }
}

/// [`strip_alternate_screen_sequences`] across a stream of chunks. A chunk
/// that ends inside one of the recognised sequences (at most 7 bytes) keeps
/// that tail back and joins it to the next chunk, so frame boundaries (16 KiB
/// history frames, live output splits) never let a switch reach the parser.
#[derive(Debug, Default, Clone)]
pub(crate) struct AltScreenStripper {
    carry: Vec<u8>,
}

impl AltScreenStripper {
    const SEQUENCES: &'static [&'static [u8]] = &[
        b"\x1b[?1049h",
        b"\x1b[?47h",
        b"\x1b[?1047h",
        b"\x1b[?1049l",
        b"\x1b[?47l",
        b"\x1b[?1047l",
        b"\x1b[?1007h",
        b"\x1b[?1007l",
    ];

    fn strip(&mut self, input: &[u8]) -> StrippedOutput {
        let mut joined = std::mem::take(&mut self.carry);
        joined.extend_from_slice(input);
        // Hold back a tail that is a proper prefix of a recognised sequence.
        let keep_from = joined
            .iter()
            .rposition(|&b| b == 0x1b)
            .filter(|&at| joined.len() - at < 8)
            .filter(|&at| {
                let tail = &joined[at..];
                Self::SEQUENCES
                    .iter()
                    .any(|seq| seq.len() > tail.len() && seq.starts_with(tail))
            });
        if let Some(at) = keep_from {
            self.carry = joined.split_off(at);
        }
        strip_alternate_screen_sequences(&joined)
    }
}

/// Output of [`strip_alternate_screen_sequences`]: the filtered bytes plus
/// the last private-mode toggles observed in the chunk (if any), so the tab
/// can track terminal state the vt100 parser never sees (alternate screen,
/// which is stripped) or ignores (alternate scroll, mode 1007).
struct StrippedOutput {
    bytes: Vec<u8>,
    /// Last alternate-screen toggle in the chunk: `Some(true)` = entered,
    /// `Some(false)` = left, `None` = no toggle seen.
    alt_screen: Option<bool>,
    /// Last alternate-scroll (DECSET/DECRST 1007) toggle in the chunk.
    alternate_scroll: Option<bool>,
}

/// Strip DEC Private Mode Set/Reset sequences that toggle the alternate
/// screen buffer.  Agents running inside the container (e.g. Claude Code
/// in TUI mode) send these, which switches the vt100 parser to an
/// alternate grid with zero scrollback — breaking mouse-wheel scrollback.
/// By filtering these sequences the parser stays on the primary grid and
/// scrollback accumulates normally.
///
/// Recognised sequences (single-parameter forms):
///   ESC[?1049h / ESC[?1049l   (alternate screen + save/restore cursor)
///   ESC[?47h   / ESC[?47l     (alternate screen, legacy)
///   ESC[?1047h / ESC[?1047l   (alternate screen, xterm)
///
/// Additionally *observes* (without stripping) the alternate-scroll mode:
///   ESC[?1007h / ESC[?1007l   (wheel → arrow keys while on alt screen)
///
/// Both observations are reported in [`StrippedOutput`] so the tab can
/// reconstruct the agent's intended terminal state.
fn strip_alternate_screen_sequences(input: &[u8]) -> StrippedOutput {
    const ALT_ON: &[&[u8]] = &[b"\x1b[?1049h", b"\x1b[?47h", b"\x1b[?1047h"];
    const ALT_OFF: &[&[u8]] = &[b"\x1b[?1049l", b"\x1b[?47l", b"\x1b[?1047l"];
    const ALT_SCROLL_ON: &[u8] = b"\x1b[?1007h";
    const ALT_SCROLL_OFF: &[u8] = b"\x1b[?1007l";

    let mut out = Vec::with_capacity(input.len());
    let mut alt_screen = None;
    let mut alternate_scroll = None;
    let mut i = 0;
    while i < input.len() {
        if input[i] == 0x1b {
            if let Some(seq) = ALT_ON.iter().find(|s| input[i..].starts_with(s)) {
                alt_screen = Some(true);
                i += seq.len();
                continue;
            }
            if let Some(seq) = ALT_OFF.iter().find(|s| input[i..].starts_with(s)) {
                alt_screen = Some(false);
                i += seq.len();
                continue;
            }
            if input[i..].starts_with(ALT_SCROLL_ON) {
                alternate_scroll = Some(true);
                out.extend_from_slice(ALT_SCROLL_ON);
                i += ALT_SCROLL_ON.len();
                continue;
            }
            if input[i..].starts_with(ALT_SCROLL_OFF) {
                alternate_scroll = Some(false);
                out.extend_from_slice(ALT_SCROLL_OFF);
                i += ALT_SCROLL_OFF.len();
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    StrippedOutput {
        bytes: out,
        alt_screen,
        alternate_scroll,
    }
}
