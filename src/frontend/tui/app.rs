//! Application state — the central TUI state object.
//!
//! `App` stores UI state only. Command execution and instance state (sessions,
//! command threads, the squad gateway) go through the Layer 2 `InstanceBackend`,
//! which builds every command through `Dispatch`
//! and the per-command frontend trait chain (WI 0142 §5).

use std::sync::Arc;

use crate::command::dispatch::catalogue::CommandCatalogue;
use crate::command::dispatch::parsed_input::ParsedCommandBoxInput;
use crate::command::dispatch::Engines;
use crate::command::instance::backend::InstanceBackend;
use crate::command::instance::local::LocalInstanceBackend;
use crate::command::instance::{
    CloseTabOutcome, InstanceParts, OpenTabRequest, StartupRun, SubmitRequest, SubmittedCommand,
};
use crate::command::stats_sampler::{ContainerStatsSampler, StatsRequest, StatsTarget};
use crate::data::config::env::Env;
use crate::data::session::SessionId;
use crate::data::session_manager::SessionManager;
use crate::frontend::tui::command_frontend::TuiPresentation;
use crate::frontend::tui::dialogs::{Dialog, DialogRequest, DialogResponse};
use crate::frontend::tui::tabs::{ExecutionPhase, Tab};
use crate::frontend::tui::text_edit::TextEdit;

/// UI focus target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    CommandBox,
    ExecutionWindow,
}

/// Status bar state.
#[derive(Debug, Clone, Default)]
pub struct StatusBar {
    pub text: String,
    /// A runtime notice (an in-place builtin state upgrade). While set it
    /// replaces the hints in the status bar; the next key press clears it.
    pub notice: Option<String>,
}

/// Hand the terminal to a host command, or take it back (see
/// `DialogRequest::TerminalRelease`).
#[derive(Debug)]
pub enum TerminalOp {
    /// `terminal_id` names the hub terminal a daemon-hosted host process
    /// runs in; the event loop bridges the real terminal to it.
    Release {
        title: String,
        terminal_id: Option<crate::data::ids::TerminalId>,
    },
    Restore,
}

mod project_navigation;
pub use project_navigation::{project_strip_width, ProjectNavigation};

/// Central TUI state. Contains NO business logic — only UI state. Instance
/// state (sessions, command threads, the squad gateway) lives behind the
/// Layer 2 [`InstanceBackend`] facade (WI 0142 §5).
pub struct App {
    pub projects: ProjectNavigation,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub active_dialog: Option<Dialog>,
    /// One queued request per tab, retained until that tab is focused. This
    /// also lets the host terminal show a background tab waiting on input.
    pub(super) pending_dialog_requests: std::collections::HashMap<SessionId, DialogRequest>,
    host_settings_focus: std::collections::HashMap<(SessionId, String), usize>,
    pub focus: Focus,
    pub catalogue: &'static CommandCatalogue,
    /// The instance this TUI presents (builtin: in-process).
    pub backend: Arc<dyn InstanceBackend>,
    pub command_input: TextEdit,
    pub suggestion_row: Vec<String>,
    pub input_error: Option<String>,
    pub status_bar: StatusBar,
    pub should_quit: bool,
    pub needs_redraw: bool,
    pub command_dialog_active: bool,
    pub command_dialog_deadline: Option<std::time::Instant>,
    /// A terminal hand-over the command thread is waiting on (WI 0149); the
    /// event loop performs it and answers.
    pub terminal_op: Option<TerminalOp>,
    pub runtime_handle: tokio::runtime::Handle,
    /// The Squad pseudo-project: its dashboard and its connection to the
    /// daemon's shared task tabs (WI 0180).
    pub squad: crate::frontend::tui::squad_project::SquadProject,
    pub owner_views: super::owner_views::OwnerViews,
    /// Samples container resource figures off the draw loop. Owns the
    /// cadence, the blocking dispatch and the one-query-per-slot rule; this
    /// module only says which slots to sample and where each sample goes
    /// (WI 0114 F-16).
    pub stats_sampler: ContainerStatsSampler,
    /// The active tab index as of the previous tick (WI 0112). Lets the tick
    /// notice a switch *away* from the squad tab and hand focus back to the
    /// command box, without every tab-switching path having to know.
    pub last_active_tab: usize,
    /// Window-management requests, claims and engine loss (WI 0142); the
    /// renderer asks it how claimed windows draw.
    pub remote_view: crate::frontend::tui::remote_tab::RemoteTabView,
    /// The Layer 2 worker controller's queue view; `None` when the TUI's
    /// worker is off (WI 0143).
    pub queue: Option<crate::frontend::tui::queue::SharedQueueSource>,
    /// Status-bar badge for new / for-you work items.
    pub queue_badge: crate::frontend::tui::queue::QueueBadge,
    /// Last snapshot generation the badge and open panel reflect.
    pub(super) queue_generation: u64,
}

impl App {
    pub fn new(
        catalogue: &'static CommandCatalogue,
        engines: Engines,
        session_manager: Arc<SessionManager>,
        initial_tab: Tab,
        runtime_handle: tokio::runtime::Handle,
    ) -> Self {
        let backend = Self::local_backend(catalogue, engines, session_manager, &runtime_handle);
        Self::with_backend(backend, initial_tab, runtime_handle)
    }

    /// The builtin engine: an in-process instance over this process's
    /// `Engines`, with the TUI's presentation hooks. Squad operations re-read
    /// the process environment each time, as the TUI always did.
    pub fn local_backend(
        catalogue: &'static CommandCatalogue,
        engines: Engines,
        session_manager: Arc<SessionManager>,
        runtime_handle: &tokio::runtime::Handle,
    ) -> Arc<dyn InstanceBackend> {
        LocalInstanceBackend::open(InstanceParts {
            catalogue,
            engines,
            session_manager,
            runtime: runtime_handle.clone(),
            env: Arc::new(Env::from_process),
            presentation: Arc::new(TuiPresentation),
        })
    }

    /// Present `backend`'s instance, starting with `initial_tab`.
    pub fn with_backend(
        backend: Arc<dyn InstanceBackend>,
        mut initial_tab: Tab,
        runtime_handle: tokio::runtime::Handle,
    ) -> Self {
        let stats_sampler = backend.stats_sampler();
        if backend.viewer_only() {
            initial_tab.host = crate::frontend::tui::tabs::TabHost::View;
        }
        // `App` accepts a pre-built tab for rendering, but the instance owns
        // the Session object. This also covers the synthetic squad tab.
        backend.adopt_session(&initial_tab.session);
        let projects = ProjectNavigation::new(backend.projects());
        let mut app = Self {
            projects,
            tabs: vec![initial_tab],
            active_tab: 0,
            active_dialog: None,
            pending_dialog_requests: std::collections::HashMap::new(),
            host_settings_focus: std::collections::HashMap::new(),
            focus: Focus::CommandBox,
            catalogue: backend.catalogue(),
            backend,
            command_input: TextEdit::new(false),
            suggestion_row: Vec::new(),
            input_error: None,
            status_bar: StatusBar::default(),
            should_quit: false,
            needs_redraw: true,
            command_dialog_active: false,
            command_dialog_deadline: None,
            terminal_op: None,
            runtime_handle,
            squad: Default::default(),
            owner_views: Default::default(),
            stats_sampler,
            last_active_tab: 0,
            remote_view: crate::frontend::tui::remote_tab::RemoteTabView::new(),
            queue: None,
            queue_badge: Default::default(),
            queue_generation: u64::MAX,
        };
        app.open_empty_selected_project_tab();
        app
    }

    /// Keep `focus` consistent with the active tab (WI 0112), once per tick:
    /// on the dashboard's grid, focus is always the grid; leaving the
    /// dashboard for another tab restores the command box. A switch between
    /// other tabs leaves focus alone, exactly as before.
    fn normalize_focus_for_active_tab(&mut self) {
        if self.dashboard_active() {
            self.focus = Focus::ExecutionWindow;
        } else if self.active_tab != self.last_active_tab
            && self
                .tabs
                .get(self.last_active_tab)
                .is_some_and(|tab| self.is_dashboard(tab))
        {
            self.focus = Focus::CommandBox;
        }
        if !self.project_empty() {
            if let Some(tab) = self.tabs.get(self.active_tab) {
                if let Some(backend) = self.backend_of(tab) {
                    backend.focus_hint(&tab.session_id);
                }
            }
        }
        self.last_active_tab = self.active_tab;
    }

    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    pub fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab]
    }

    /// A standalone secondary view has no run lifetime of its own.
    pub fn active_owner_view(&self) -> bool {
        self.tabs
            .get(self.active_tab)
            .is_some_and(|tab| tab.host == crate::frontend::tui::tabs::TabHost::View)
    }

    pub fn switch_to_prev_tab(&mut self) {
        self.cycle_project_tab(false);
    }

    pub fn switch_to_next_tab(&mut self) {
        self.cycle_project_tab(true);
    }

    fn cycle_project_tab(&mut self, next: bool) {
        let visible = self.visible_tab_indices();
        if visible.is_empty() {
            return;
        }
        let current = visible
            .iter()
            .position(|i| *i == self.active_tab)
            .unwrap_or(0);
        let target = if next {
            (current + 1) % visible.len()
        } else {
            (current + visible.len() - 1) % visible.len()
        };
        self.active_tab = visible[target];
        let tab = self.active_tab();
        if let Some(backend) = self.backend_of(tab) {
            backend.focus_hint(&tab.session_id);
        }
    }

    /// The tabs of this TUI's own projects (not the Squad group). Closing
    /// the last of them quits, as closing the last tab always did.
    pub fn project_tab_count(&self) -> usize {
        self.tabs
            .iter()
            .filter(|tab| {
                !self.outside_projects(tab) && self.owner_views.source(tab.session_id).is_none()
            })
            .count()
    }

    /// Closing the active tab would quit the TUI.
    pub fn closing_active_tab_quits(&self) -> bool {
        let tab = self.active_tab();
        tab.host == crate::frontend::tui::tabs::TabHost::Own
            && !self.outside_projects(tab)
            && self.project_tab_count() <= 1
    }

    /// Say why the active tab stays open, in the status bar until the next
    /// key press.
    pub fn refuse_close(&mut self, reason: String) {
        self.status_bar.notice = Some(reason.clone());
        self.status_bar.text = reason;
        self.needs_redraw = true;
    }

    /// Show the engine's close grace countdown for the active tab, like the
    /// yolo countdown and below it in priority: no second timer, the engine
    /// ticks it and the modal follows. Never covers another dialog.
    fn refresh_tab_closing_dialog(&mut self) {
        let shown = self.tabs[self.active_tab].shown_closing().map(|closing| {
            crate::frontend::tui::dialogs::TabClosingState {
                outcome: closing_outcome_text(closing.reason).to_string(),
                remaining_secs: closing.remaining_secs,
            }
        });
        match shown {
            Some(state)
                if matches!(self.active_dialog, None | Some(Dialog::TabClosing(_)))
                    && !self.command_dialog_active =>
            {
                self.active_dialog = Some(Dialog::TabClosing(state));
            }
            None if matches!(self.active_dialog, Some(Dialog::TabClosing(_))) => {
                self.active_dialog = None;
            }
            _ => {}
        }
    }

    /// Close the active tab through the instance that holds it. A tab that
    /// refuses to close (the dashboard) stays, with its reason in the status
    /// bar; every close route ends here.
    pub fn close_active_tab(&mut self) {
        if self.detach_active_owner_view() {
            return;
        }
        if self.active_owner_view() {
            self.should_quit = true;
            return;
        }
        if let Some(reason) = self.active_tab().close_refusal_text() {
            self.refuse_close(reason);
            return;
        }
        // The instance cancels the command it runs in this tab (an attach
        // session included, which has nowhere left to draw) and drops the tab
        // from its order; for a shared instance's tab that is the same close
        // every other frontend of it sees. The view list below is ours.
        let quits = self.closing_active_tab_quits();
        let tab = self.active_tab();
        let outcome = self
            .backend_of(tab)
            .map(|backend| backend.close_tab(&tab.session_id))
            .unwrap_or(CloseTabOutcome::Closed);
        // An ended instance admits nothing more, so its last-tab policy
        // decides the quit as much as our own view list does.
        let own = tab.host == crate::frontend::tui::tabs::TabHost::Own;
        if quits || (own && outcome == CloseTabOutcome::ClosedLastTab) || self.tabs.len() <= 1 {
            self.should_quit = true;
            return;
        }
        let session_id = self.tabs[self.active_tab].session_id;
        self.close_owner_views_of(session_id);
        self.pending_dialog_requests.remove(&session_id);
        self.tabs.remove(self.active_tab);
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
        self.refresh_project_projection();
        // The removed index must not survive as `last_active_tab`, or a tab
        // that later lands on it could be mistaken for the one that closed.
        self.last_active_tab = self.last_active_tab.min(self.tabs.len().saturating_sub(1));
    }

    /// Submit a parsed command into the active tab. The instance builds and
    /// spawns it (channels, command frontend, `Dispatch`, command thread —
    /// `EngineInstance::submit`) and cancels whatever the tab was running;
    /// this resets the tab's view for the new command and binds the returned
    /// feeds to it.
    pub fn spawn_command(&mut self, parsed: ParsedCommandBoxInput) {
        self.spawn_command_with_lease(parsed, None);
    }

    pub(crate) fn spawn_command_with_lease(
        &mut self,
        parsed: ParsedCommandBoxInput,
        lease_id: Option<String>,
    ) {
        if self.project_empty() {
            return;
        }
        // A tab whose command its owner supplies takes no typed commands
        // (the engine refuses them too; this says so without a round trip).
        if !self.active_tab().submittable {
            self.status_bar.text = NOT_SUBMITTABLE_TEXT.to_string();
            return;
        }
        let Some(backend) = self.backend_of(self.active_tab()) else {
            self.status_bar.text = "this tab's engine is not reachable".to_string();
            return;
        };
        if let Err(error) = backend.admit(&parsed.path) {
            self.status_bar.text = error.to_string();
            return;
        }
        // A pinned tab the presenter built registers its session on first
        // use.
        if backend.tab_id(&self.active_tab().session_id).is_none() {
            backend.adopt_session(&self.active_tab().session);
        }

        self.clear_active_tab_for_new_command();
        let terminal_attach = self.catalogue.is_terminal_attach(&parsed.path);
        let label = parsed
            .args
            .argument("name")
            .or_else(|| parsed.args.argument("id"))
            .unwrap_or_else(|| parsed.path.join(" "));
        let tab = self.active_tab_mut();
        // The viewer marker is set at submit and owned by the tab (WI 0180
        // §9); its token is this command's, never the producer's.
        tab.viewer = terminal_attach.then(|| {
            crate::frontend::tui::viewer::ViewerSession::new(
                label,
                tab.shared.command_cancel.clone(),
            )
        });
        let tab = self.active_tab();
        let initial_size = initial_pty_size(
            terminal_size()
                .map(|(cols, rows)| (cols.saturating_sub(self.project_strip_width(cols)), rows)),
            tab.git_sidebar_state,
        );
        let viewer = tab.viewer.is_some();
        let request = SubmitRequest {
            lease_id,
            session_id: tab.session_id,
            parsed,
            feeds: tab.shared(),
            pty_size: initial_size,
            viewer,
        };
        let submitted = match backend.submit(request) {
            Ok(submitted) => submitted,
            Err(error) => {
                self.active_tab_mut().viewer = None;
                self.status_bar.text = error.to_string();
                return;
            }
        };
        let idx = self.active_tab;
        self.bind_submitted(idx, submitted, initial_size);
    }

    /// Bind a tab's startup run (the instance chose and started it) to the
    /// tab view at `idx`. `pty_size` is the size the tab was opened with.
    pub fn bind_startup(&mut self, idx: usize, startup: StartupRun, pty_size: (u16, u16)) {
        if self.backend.viewer_only()
            && self.tabs[idx].host == crate::frontend::tui::tabs::TabHost::Own
        {
            self.tabs[idx].host = crate::frontend::tui::tabs::TabHost::View;
        }
        match startup {
            StartupRun::NotStarted => {}
            StartupRun::Started(submitted) => {
                // A restored attach has the same viewer lifecycle as one
                // submitted from the command box.
                let tab = &mut self.tabs[idx];
                if let Some(command) = tab.session.state().current_command.as_ref() {
                    let path: Vec<_> = command.subcommand.split_whitespace().collect();
                    if self.catalogue.is_terminal_attach(&path) {
                        tab.viewer = Some(crate::frontend::tui::viewer::ViewerSession::new(
                            command.subcommand.clone(),
                            tab.shared.command_cancel.clone(),
                        ));
                    }
                }
                self.bind_submitted(idx, submitted, pty_size);
            }
            StartupRun::Refused(error) => self.status_bar.text = error.to_string(),
        }
    }

    /// Bind a submitted command's feeds to the tab view at `idx`.
    fn bind_submitted(&mut self, idx: usize, submitted: SubmittedCommand, size: (u16, u16)) {
        let Some(tab) = self.tabs.get_mut(idx) else {
            return;
        };
        tab.command_result_rx = Some(submitted.feeds.command_result_rx);
        tab.dialog_request_rx = Some(submitted.feeds.dialog_request_rx);
        tab.dialog_response_tx = Some(submitted.feeds.dialog_response_tx);
        tab.reported_pty_size = Some(size);

        // Install the command's container slot (the N==1 case of the unified
        // slot model), replacing any slots from the previous command. Its
        // `ContainerInfo` lets the overlay title show the agent name and
        // elapsed time before the engine reports the actual container name;
        // the parser starts at the computed overlay size so agents never lay
        // out against an 80x24 default.
        let display = submitted.display;
        // The slot shows the submitted launch exactly as Layer 2 handed it
        // over: usually unknown until the command describes it, never a
        // previewed agent or the viewer's runtime.
        tab.start_container(submitted.launch, String::new(), size.0, size.1);
        if let Some(slot) = tab.focused_slot_mut() {
            slot.bind_io(submitted.slot_io);
        }
        tab.suppress_container_auto_open = false;
        tab.yolo_mode = display.unattended;
    }

    /// Reset the active tab's per-command view state so a new command starts
    /// with a fresh log, no workflow overview, and no stale hit-test rect.
    ///
    /// One of `spawn_command`'s labelled sections, lifted out by WI 0114 F-51.
    fn clear_active_tab_for_new_command(&mut self) {
        let tab = self.active_tab_mut();

        tab.shared.reset_for_new_command();
        tab.scroll_offset = 0;

        // Lifecycle handles are replaced before the next command is built.
        tab.last_overview_rect = None;
        tab.last_overview_hlayout = None;
        tab.last_workflow_invocation_id = None;
        tab.workflow_overview_hscroll_offset = 0;
        tab.workflow_overview_hscroll_follow = true;
        tab.engine_tx = None;
    }

    /// The agent-window PTY size a new directory tab (git sidebar closed)
    /// opens with on the current terminal.
    pub fn new_tab_pty_size() -> (u16, u16) {
        initial_pty_size(
            terminal_size(),
            crate::frontend::tui::git_sidebar::GitSidebarState::Closed,
        )
    }

    /// Open a directory tab through the instance — which registers it and
    /// starts its startup command — then create its view and bind that run.
    pub fn add_tab(
        &mut self,
        dir: std::path::PathBuf,
        opts: crate::data::session::SessionOpenOptions,
    ) -> Result<usize, crate::command::error::CommandError> {
        let pty_size = initial_pty_size(
            terminal_size()
                .map(|(cols, rows)| (cols.saturating_sub(self.project_strip_width(cols)), rows)),
            crate::frontend::tui::git_sidebar::GitSidebarState::Closed,
        );
        let opened = self.backend.open_tab(OpenTabRequest {
            dir,
            options: opts,
            pty_size,
        })?;
        let (tab, startup) = Tab::from_opened(opened);
        self.tabs.push(tab);
        let idx = self.tabs.len() - 1;
        self.bind_startup(idx, startup, pty_size);
        Ok(idx)
    }

    /// Add a tab view the presenter built itself (the squad tab, test
    /// fixtures), registering its session with the instance first.
    pub fn push_tab(&mut self, tab: Tab) -> usize {
        self.backend.adopt_session(&tab.session);
        self.tabs.push(tab);
        self.tabs.len() - 1
    }

    /// Report each tab's current agent-window PTY size to the instance when
    /// it changed (terminal resize, git sidebar toggle). D8: the frontend
    /// chooses the size, and the instance starts every later launch in the
    /// tab — a workflow step, a parallel peer, an attach — at it.
    fn report_pty_sizes(&mut self) {
        let strip_width = self.project_strip_width(terminal_size().map_or(80, |s| s.0));
        let terminal = terminal_size()
            .map(|(cols, rows)| (cols.saturating_sub(self.project_strip_width(cols)), rows));
        for index in 0..self.tabs.len() {
            let backend = self.backend_of(&self.tabs[index]);
            let tab = &mut self.tabs[index];
            tab.project_strip_width = strip_width;
            let size = initial_pty_size(terminal, tab.git_sidebar_state);
            if tab.reported_pty_size != Some(size) {
                if let Some(backend) = backend {
                    backend.resize_tab(&tab.session_id, size);
                }
                tab.reported_pty_size = Some(size);
            }
        }
    }

    /// Tick all tabs: drain container output, poll for command completion,
    /// poll for stats results, and recompute the per-tab stuck flag.
    pub fn tick_all_tabs(&mut self) {
        self.poll_project_operations();
        self.refresh_project_projection();
        self.poll_project_selection(std::time::Instant::now());
        if self.command_dialog_active
            && self
                .command_dialog_deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            super::dialog_router::dismiss_dialog(self);
            self.command_dialog_deadline = None;
        }
        self.refresh_tabs_from_sessions();
        self.tick_task_editors();
        self.refresh_agents_context();
        self.drain_stats_samples();
        self.request_stats_round();
        self.refresh_yolo_countdown_dialog();
        self.report_pty_sizes();
        // Last, so the window-management transitions of this tick are
        // reported and engine events land before the next frame.
        self.tick_queue();
        crate::frontend::tui::remote_tab::RemoteTabView::sync(self);
        self.refresh_project_projection();
    }

    /// Mirror the worker controller's queue into the badge (and the open
    /// panel) whenever its generation changes (WI 0143).
    fn tick_queue(&mut self) {
        let Some(source) = self.queue.clone() else {
            return;
        };
        let generation = source.generation();
        if generation == self.queue_generation {
            return;
        }
        self.queue_generation = generation;
        let snapshot = source.snapshot();
        if let Some(Dialog::QueuePanel(state)) = &mut self.active_dialog {
            state.apply(snapshot);
            source.mark_seen();
            self.queue_badge = Default::default();
        } else {
            self.queue_badge = crate::frontend::tui::queue::QueueBadge {
                for_you: snapshot.for_you,
                new: snapshot.new_since_seen,
            };
        }
        self.needs_redraw = true;
    }

    /// Advance every tab: adopt its session's state, drain its container and
    /// dialog channels, and recompute what the renderer needs.
    fn refresh_tabs_from_sessions(&mut self) {
        // The Squad connection's events land before the tab loop, so a task
        // tab the daemon opened is polled on the very same tick it appears.
        self.tick_squad_project();
        self.tick_owner_views();
        self.normalize_focus_for_active_tab();

        // Adopt each session's in-flight state before the per-tab work below,
        // so everything this tick renders or decides sees the same phase
        // (decision Q3, WI 0114 F-22). `try_read` rather than `read`: the tick
        // is synchronous, a command thread may hold the write lock, and one
        // skipped frame is invisible at a ~16ms tick.
        for index in 0..self.tabs.len() {
            let snapshot = self
                .backend_of(&self.tabs[index])
                .and_then(|backend| backend.session_snapshot(&self.tabs[index].session_id));
            if let Some(session) = snapshot {
                self.tabs[index].refresh_from_session(&session);
            }
        }

        for tab in self.tabs.iter_mut() {
            // Lifecycle events carry identity and I/O together, in engine order.
            tab.drain_container_slot_events();
            tab.drain_container_output();
            tab.poll_command_completion();
            tab.drain_stuck_events();
            // Restart the git poll task if the worktree path changed.
            tab.refresh_git_poll();

            // TUI-4: keep every slot's parser and PTY in lockstep with the
            // actual rendered overlay dimensions. The overlay size varies
            // with Workflow Overview height and other dynamic chrome; the
            // initial `compute_container_inner_size` estimate may not match.
            // All slots render into the same maximized overlay when focused,
            // so they all track the same size; syncing the background slots
            // too means Ctrl-S never swaps in a stale grid.
            if tab.container_window_state
                != crate::frontend::tui::tabs::ContainerWindowState::Hidden
            {
                if let Some(inner) = tab.container_inner_area {
                    for slot in &mut tab.container_slots {
                        let (vt_rows, vt_cols) = slot.vt100_parser.screen().size();
                        if vt_cols != inner.width || vt_rows != inner.height {
                            slot.vt100_parser
                                .screen_mut()
                                .set_size(inner.height, inner.width);
                            if let Some(ref tx) = slot.container_resize_tx {
                                let _ = tx.send((inner.width, inner.height));
                            }
                        }
                    }
                }
            }
        }
        let requests: Vec<_> = self
            .tabs
            .iter_mut()
            .enumerate()
            .filter_map(|(index, tab)| {
                tab.owner_view_request
                    .take()
                    .map(|request| (index, request))
            })
            .collect();
        for (index, request) in requests {
            self.begin_owner_view(index, request);
        }
    }

    /// Refresh the TUI context shared with `agents status`.
    ///
    /// Each tab holds a shared slot; the `agents status --watch` loop reads it
    /// on every tick so it always sees current container-name and stuck state.
    fn refresh_agents_context(&mut self) {
        {
            use crate::command::commands::agents::{AgentsTuiContext, TuiTabSnapshot};
            let snapshots: Vec<TuiTabSnapshot> = self
                .tabs
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let container_name = t
                        .focused_slot()
                        .and_then(|s| s.container_info.as_ref())
                        .map(|info| info.container_name.clone())
                        .filter(|n| !n.is_empty());
                    let command_label = match &t.execution_phase {
                        ExecutionPhase::Running { command } => command.clone(),
                        ExecutionPhase::Done { command, .. } => command.clone(),
                        ExecutionPhase::Error { command, .. } => command.clone(),
                        ExecutionPhase::Idle => String::new(),
                    };
                    TuiTabSnapshot {
                        tab_number: (i + 1) as u32,
                        container_name,
                        is_stuck: t.stuck,
                        program_status: t.program_status(),
                        command_label,
                    }
                })
                .collect();
            let ctx = AgentsTuiContext::new(snapshots);
            for tab in &self.tabs {
                if let Ok(mut g) = tab.shared.tui_context_shared.lock() {
                    *g = ctx.clone();
                }
            }
        }
    }

    /// Route each arrived stats sample to the slot it was polled for.
    ///
    /// Matched by launch identity, including across retries and tab-index shifts.
    fn drain_stats_samples(&mut self) {
        // The sampler echoes our opaque launch identity in `step_name`. A
        // tab index alone can be reused after a close, and step names repeat.
        for sample in self.stats_sampler.drain() {
            if sample.key >= self.tabs.len() {
                continue;
            }
            let tab = &mut self.tabs[sample.key];
            let info = tab
                .container_slots
                .iter_mut()
                .find(|s| s.launch_id().to_string() == sample.step_name)
                .and_then(|s| s.container_info.as_mut());
            if let Some(info) = info {
                info.record_stats(sample.stats);
            }
        }
    }

    /// Ask the sampler for a fresh round when one is due.
    ///
    /// Which slots to sample is the only part of this the view owns; the
    /// cadence, the off-thread dispatch and the one-query-per-slot rule are
    /// the sampler's (F-16).
    fn request_stats_round(&mut self) {
        // Ask for a fresh round when the sampler says one is due. Which slots
        // to sample is the only part of this the view owns; the cadence, the
        // off-thread dispatch and the one-query-per-slot rule are the
        // sampler's (F-16).
        if self.stats_sampler.due() {
            let requests: Vec<StatsRequest> = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, tab)| {
                    matches!(
                        tab.execution_phase,
                        crate::frontend::tui::tabs::ExecutionPhase::Running { .. }
                    )
                })
                .flat_map(|(key, tab)| {
                    stats_poll_targets(tab)
                        .into_iter()
                        .map(move |(step_name, target)| StatsRequest {
                            key,
                            step_name,
                            target,
                        })
                })
                .collect();
            self.stats_sampler.poll(requests);
        }
    }

    /// Open, update or close the yolo-countdown modal for the on-screen agent.
    ///
    /// The engine sets the countdown state through the frontend trait; this
    /// renders it as a modal dialog over the agent it belongs to
    /// ([`Tab::on_screen_countdown`]): the focused parallel step's own, else
    /// the tab's sequential one. Other parallel agents show their countdown
    /// in their minimized bar instead. Recomputed every tick, so rotating the
    /// focus with Ctrl-S opens/closes the modal for whichever agent is now
    /// on screen, and a dismissed countdown stays closed.
    fn refresh_yolo_countdown_dialog(&mut self) {
        for tab in &mut self.tabs {
            tab.settle_countdown_dismissal();
        }
        if self.project_empty() || self.project_modal() || self.projects.highlight.is_some() {
            return;
        }
        let active = self.active_tab;
        let yolo_snapshot = self.tabs[active].on_screen_countdown();
        if let Some(state) = yolo_snapshot {
            if state.remaining_secs == 0 && self.command_dialog_active {
                super::dialog_router::dismiss_dialog(self);
            }
            if !self.command_dialog_active {
                self.active_dialog = Some(Dialog::WorkflowYoloCountdown(
                    crate::frontend::tui::dialogs::WorkflowYoloCountdownState {
                        step_name: state.step_name.clone(),
                        remaining_secs: state.remaining_secs,
                        kind: state.kind,
                    },
                ));
            }
        } else if matches!(self.active_dialog, Some(Dialog::WorkflowYoloCountdown(_))) {
            self.active_dialog = None;
        }
        self.refresh_tab_closing_dialog();

        // WI 0102: keep the squad task-detail modal live from the active
        // tab's snapshot, matching on the task name it was opened for.
        if matches!(self.active_dialog, Some(Dialog::SquadTaskDetail(_))) {
            let snapshot = self
                .active_dashboard()
                .and_then(|state| state.snapshot.lock().ok().map(|g| g.clone()));
            if let (Some(Dialog::SquadTaskDetail(detail)), Some(snapshot)) =
                (&mut self.active_dialog, snapshot)
            {
                if let Some(task) = snapshot.tasks.iter().find(|c| c.id == detail.task.id) {
                    detail.task = task.clone();
                } else if snapshot.loaded && !snapshot.list_failed {
                    self.active_dialog = None;
                    self.status_bar.notice = Some("The selected task no longer exists".into());
                    self.needs_redraw = true;
                }
            }
        }

        // The run-history modal is kept live the same way. `snapshot.runs`
        // holds the history of the *selected* task, so it is only copied in
        // while the selection is still the task the modal was opened for —
        // otherwise the modal would quietly start showing another task's runs.
        if matches!(self.active_dialog, Some(Dialog::SquadTaskHistory(_))) {
            let polled = self.active_dashboard().and_then(|state| {
                let snapshot = state.snapshot.lock().ok().map(|g| g.clone())?;
                Some(snapshot)
            });
            if let (Some(Dialog::SquadTaskHistory(history)), Some(snapshot)) =
                (&mut self.active_dialog, polled)
            {
                if let Some(runs) = snapshot.runs_for(&history.task_id) {
                    // An open run detail follows its run by id, so a run that
                    // finishes while it is up shows its final status. A run
                    // pruned from the history keeps its last copy.
                    if let Some(detail) = history.run_detail.as_mut() {
                        if let Some(run) = runs.iter().find(|r| r.id == detail.run.id) {
                            detail.run = run.clone();
                        }
                        if let Some((run_id, result)) = &snapshot.run_workflow {
                            if run_id == &detail.run.id {
                                detail.workflow = match result.clone() {
                                    Ok(workflow) => {
                                        crate::frontend::tui::dialogs::RunWorkflowLoad::Loaded(
                                            workflow,
                                        )
                                    }
                                    Err(error) => {
                                        crate::frontend::tui::dialogs::RunWorkflowLoad::Failed(
                                            error,
                                        )
                                    }
                                };
                            }
                        }
                    }
                    history.runs = runs.to_vec();
                    history.loaded = true;
                    // A shrinking history (older runs pruned) must not leave
                    // the selection past its end.
                    history.selected = history.selected.min(history.runs.len().saturating_sub(1));
                }
            }
        }
    }

    /// Show runtime notices in the status bar (the same one-line text the
    /// CLI prints on stderr).
    pub fn show_runtime_notices(&mut self, notices: Vec<String>) {
        if !notices.is_empty() {
            self.status_bar.notice = Some(notices.join("; "));
        }
    }

    /// Pick up notices from a runtime that opened after startup (a deferred
    /// builtin backend whose first open was retried by a later command).
    pub fn poll_runtime_notices(&mut self) {
        let notices = self.backend.take_runtime_notices();
        self.show_runtime_notices(notices);
    }

    /// Check the active tab's dialog_request_rx and open the corresponding
    /// dialog in the App.
    pub fn poll_dialog_requests(&mut self) {
        self.host_settings_focus
            .retain(|(id, _), _| self.tabs.iter().any(|tab| tab.session_id == *id));
        self.pending_dialog_requests
            .retain(|id, _| self.tabs.iter().any(|tab| tab.session_id == *id));
        for tab in &self.tabs {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.pending_dialog_requests.entry(tab.session_id)
            {
                if let Some(request) = tab
                    .dialog_request_rx
                    .as_ref()
                    .and_then(|rx| rx.try_recv().ok())
                {
                    entry.insert(request);
                }
            }
        }
        if self.project_empty() || self.project_modal() || self.projects.highlight.is_some() {
            return;
        }
        self.dismiss_stale_report_boards();
        let request = self
            .pending_dialog_requests
            .remove(&self.tabs[self.active_tab].session_id);

        if let Some(request) = request {
            let dialog = match request {
                DialogRequest::YesNo { title, body } => Dialog::YesNo { title, body },
                DialogRequest::TextInput {
                    title,
                    prompt,
                    default_text,
                } => {
                    let mut editor = TextEdit::new(false);
                    if let Some(text) = default_text {
                        editor.set_text(&text);
                    }
                    Dialog::TextInput {
                        title,
                        prompt,
                        editor,
                    }
                }
                DialogRequest::SecretInput { title, prompt } => Dialog::SecretInput {
                    title,
                    prompt,
                    buffer: crate::frontend::tui::dialogs::SecretBuffer::default(),
                },
                // The event loop owns the terminal: park the operation for it
                // and let it answer once the screen has changed.
                DialogRequest::TerminalRelease { title, terminal_id } => {
                    self.terminal_op = Some(TerminalOp::Release { title, terminal_id });
                    return;
                }
                DialogRequest::TerminalRestore => {
                    self.terminal_op = Some(TerminalOp::Restore);
                    return;
                }
                // Every round (first open, after a commit, reopen from the
                // review) restores Layer 2's echoed cursor; a round that
                // follows a commit replaces the modal still on screen.
                DialogRequest::NamingEditor(request) => Dialog::NamingEditor(
                    crate::frontend::tui::dialogs::NamingEditorState::new(request),
                ),
                DialogRequest::MultilineInput {
                    title,
                    prompt,
                    default_text,
                } => Dialog::MultilineInput {
                    title,
                    prompt,
                    editor: {
                        let mut editor = TextEdit::new(true);
                        if let Some(text) = default_text {
                            editor.set_text(&text);
                        }
                        editor
                    },
                },
                DialogRequest::ListPicker { title, items } => Dialog::ListPicker {
                    title,
                    items,
                    selected: 0,
                },
                DialogRequest::WorkflowControlBoard(state) => Dialog::WorkflowControlBoard(state),
                DialogRequest::WorkflowStepConfirm(state) => Dialog::WorkflowStepConfirm(state),
                DialogRequest::MountScope(state) => Dialog::MountScope(state),
                DialogRequest::ConfigShow {
                    rows,
                    selected,
                    rejected,
                } => {
                    let selected = selected.min(rows.len().saturating_sub(1));
                    let mut state = crate::frontend::tui::dialogs::ConfigShowState {
                        rows,
                        selected,
                        editing: false,
                        edit_column: 0,
                        editor: TextEdit::new(false),
                        new_entry: None,
                        error: None,
                        context_pending: false,
                        key_hints: None,
                        inspector: Default::default(),
                    };
                    // A rejected edit reopens in edit mode with the typed
                    // value preserved and the reason displayed, so the user
                    // corrects it instead of retyping from scratch.
                    if let Some(rej) = rejected {
                        crate::frontend::tui::dialogs::reopen_rejected_config_edit(&mut state, rej);
                    }
                    Dialog::ConfigShow(state)
                }
                DialogRequest::Custom {
                    title,
                    body,
                    keys,
                    dismiss_label,
                } => Dialog::Keyed(
                    crate::data::dialog::ReviewRequest::new(
                        title,
                        String::new(),
                        keys,
                        vec![],
                        dismiss_label,
                    )
                    // Prose: Layer 2 bodies are sentences; word-wrap them.
                    .with_body(crate::data::dialog::ReviewBody::Prose(body))
                    .into(),
                ),
                DialogRequest::Review(state) => Dialog::Review(state.into()),
                DialogRequest::HostSettingsSizes(view) => self.host_settings_dialog(
                    super::dialogs::host_settings::HostSettingsView::Sizes(view),
                ),
                // The editor outlives each round trip to its command, so it
                // is kept beside the tab, not in `active_dialog`.
                DialogRequest::SquadTaskEditor(view) => {
                    self.show_task_editor(*view);
                    return;
                }
                DialogRequest::HostSettingsExclusions(view) => self.host_settings_dialog(
                    super::dialogs::host_settings::HostSettingsView::Exclusions(view),
                ),
            };
            self.active_dialog = Some(dialog);
            self.command_dialog_active = true;
            self.command_dialog_deadline = self
                .active_tab()
                .shared
                .yolo_state
                .lock()
                .ok()
                .and_then(|state| {
                    state.as_ref().map(|s| {
                        std::time::Instant::now() + std::time::Duration::from_secs(s.remaining_secs)
                    })
                });
        }
    }

    /// Close completed progress dialogs and any workflow board the agent's own report opened once
    /// the command says the agent resumed before the user touched it (see
    /// `TuiCommandFrontend::ask_report_dialog`). A visible board is closed;
    /// one still queued for a background tab is dropped. Either way the
    /// command gets `Dismissed`, and the step keeps running.
    fn dismiss_stale_report_boards(&mut self) {
        for index in 0..self.tabs.len() {
            if !self.tabs[index].shared.signals.take_report_dialog_dismiss() {
                continue;
            }
            let session = self.tabs[index].session_id;
            let visible = index == self.active_tab
                && (matches!(
                    self.active_dialog,
                    Some(Dialog::WorkflowControlBoard(_) | Dialog::WorkflowStepConfirm(_))
                ) || matches!(&self.active_dialog, Some(Dialog::Review(review)) if review.auto_close));
            let queued = self
                .pending_dialog_requests
                .get(&session)
                .is_some_and(DialogRequest::auto_closes);
            if visible {
                self.active_dialog = None;
                self.command_dialog_active = false;
                self.command_dialog_deadline = None;
                self.needs_redraw = true;
            } else if queued {
                self.pending_dialog_requests.remove(&session);
            } else {
                continue;
            }
            if let Some(tx) = &self.tabs[index].dialog_response_tx {
                let _ = tx.send(DialogResponse::Dismissed);
            }
        }
    }

    /// A workflow board owns activity even when another parallel slot was
    /// focused before it opened.
    pub(super) fn activity_step_name(&self) -> Option<&str> {
        match &self.active_dialog {
            Some(Dialog::WorkflowControlBoard(board)) => Some(&board.focused_step_name),
            Some(Dialog::WorkflowStepConfirm(board)) => Some(&board.completed_step),
            _ => self
                .active_tab()
                .focused_slot()
                .map(|slot| slot.step_name.as_str())
                .filter(|name| !name.is_empty()),
        }
    }

    /// Send a dialog response through the active tab's dialog_response_tx.
    pub fn send_dialog_response(&mut self, response: DialogResponse) {
        if let Some(Dialog::HostSettings(state)) = &self.active_dialog {
            self.host_settings_focus.insert(
                (self.tabs[self.active_tab].session_id, state.key()),
                state.selected,
            );
        }
        let tab = &self.tabs[self.active_tab];
        tab.shared.signals.take_report_dialog_dismiss();
        if let Some(ref tx) = tab.dialog_response_tx {
            let _ = tx.send(response);
        }
    }

    fn host_settings_dialog(
        &self,
        view: super::dialogs::host_settings::HostSettingsView,
    ) -> Dialog {
        let mut state = super::dialogs::host_settings::HostSettingsState::new(view, 0);
        if let Some(selected) = self
            .host_settings_focus
            .get(&(self.tabs[self.active_tab].session_id, state.key()))
        {
            state.selected = (*selected).min(state.len().saturating_sub(1));
        }
        Dialog::HostSettings(state)
    }

    pub fn update_suggestions(&mut self) {
        let partial = self.command_input.text.as_str();
        if partial.is_empty() {
            self.suggestion_row.clear();
            return;
        }
        let completions = self.catalogue.tui_completions(partial);
        self.suggestion_row = completions.into_iter().map(|c| c.completion).collect();
    }
}

/// Which of a tab's container slots to poll for stats this tick, keyed by the
/// slot's launch identity, so a sample cannot cross a retry or tab close.
///
/// Every slot whose container name is known is polled — during a parallel
/// group that means all N containers, not just the focused one.
///
/// A slot whose launch has not published its container name yet is not
/// polled: it waits for `SequentialRunning`/`ContainerName`, exactly as the
/// daemon relay does. No other running container stands in for it (another
/// tab's, or the previous launch's). Samples update only stats; lifecycle
/// events own the container identity.
pub(crate) fn stats_poll_targets(tab: &Tab) -> Vec<(String, StatsTarget)> {
    tab.container_slots
        .iter()
        .filter_map(|slot| {
            let info = slot.container_info.as_ref()?;
            (!info.container_name.is_empty()).then(|| {
                (
                    slot.launch_id().to_string(),
                    StatsTarget::Named(info.container_name.clone()),
                )
            })
        })
        .collect()
}

/// The PTY grid a container should start with, derived from the terminal.
///
/// Without this a TUI agent inside the container lays out against an 80x24
/// default until the first SIGWINCH. Falls back to 80x24 when the terminal
/// size cannot be read at all. One of `spawn_command`'s labelled sections,
/// lifted out by WI 0114 F-51.
fn initial_pty_size(
    terminal: Option<(u16, u16)>,
    git_sidebar_state: crate::frontend::tui::git_sidebar::GitSidebarState,
) -> (u16, u16) {
    match terminal {
        Some((cols, rows)) => {
            let sidebar = crate::frontend::tui::git_sidebar::sidebar_width(cols, git_sidebar_state);
            crate::frontend::tui::event_loop::compute_container_inner_size(
                cols.saturating_sub(sidebar),
                rows,
            )
        }
        None => (80u16, 24u16),
    }
}

/// This process's terminal size, the input to every PTY-size decision.
fn terminal_size() -> Option<(u16, u16)> {
    crossterm::terminal::size().ok()
}

/// What the status bar says for a tab that takes no typed commands.
pub(crate) const NOT_SUBMITTABLE_TEXT: &str =
    "this tab runs its own workflow and takes no commands";

/// How a finished run ended, for the close countdown.
fn closing_outcome_text(reason: crate::data::instance_snapshot::RunEndWire) -> &'static str {
    use crate::data::instance_snapshot::RunEndWire;
    match reason {
        RunEndWire::Completed => "Completed",
        RunEndWire::Failed => "Failed",
        RunEndWire::Cancelled => "Cancelled",
        RunEndWire::Declined => "Declined",
    }
}
