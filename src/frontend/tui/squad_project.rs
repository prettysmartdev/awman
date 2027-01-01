//! The Squad pseudo-project (WI 0180): the sidebar entry's tabs.
//!
//! Selecting Squad shows its tab group: the dashboard first (a pinned tab
//! this TUI owns, rendering the task grid), then one tab per running task.
//! Task tabs are the daemon's: the resident Squad tab set holds them, and
//! this module only opens a second frontend connection to it
//! ([`SquadConnector`]) on either TUI backend, adopts every engine-opened tab
//! as an ordinary [`Tab`] (`Tab::from_engine`) in the background, keeps their
//! engine facts current and drops them when the engine closes them. Each task
//! tab is then drawn, keyed and closed by the same code as any other tab.
//!
//! This is one of the allowed Squad-specific modules (the sidebar entry,
//! the dashboard and their keys); nothing here runs, renders or controls a
//! workflow.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::command::commands::squad::gateway::TaskGateway;
use crate::command::commands::squad::supervisor::{SquadStartError, SquadStartupResult};
use crate::command::instance::backend::{BackendEvent, BackendLoss, InstanceBackend};
use crate::data::dialog::{DialogRequest, DialogResponse};
use crate::data::frontend_protocol::TabKindWire;
use crate::data::ids::TabId;
use crate::data::instance_snapshot::{SquadEntry, SquadEntryStatus};
use crate::data::session::{Session, SessionId};
use crate::data::squad_task_editor::{TaskEditorAction, TaskEditorTarget, TaskEditorView};
use crate::frontend::tui::app::{App, Focus};
use crate::frontend::tui::dialogs::squad_task_editor::{EditorEvent, Link, SquadTaskEditor};
use crate::frontend::tui::dialogs::Dialog;
use crate::frontend::tui::squad_state::SquadTabState;
use crate::frontend::tui::tabs::{Tab, TabHost};

/// The dashboard's tab-bar label.
pub const DASHBOARD_LABEL: &str = "squad";
/// Why the dashboard refuses every close route (until the daemon's own
/// dashboard text arrives, which is the same sentence).
pub const DASHBOARD_CLOSE_REFUSAL: &str = "The Squad dashboard cannot be closed.";
/// What the inactive command box says on the dashboard.
pub const DASHBOARD_COMMAND_BOX_TEXT: &str =
    "  Use \u{2191} \u{2193} \u{2190} \u{2192} and Enter to navigate the squad dashboard \u{00b7} Ctrl-T new task";
/// What the dashboard shows while the daemon cannot be reached.
pub const UNREACHABLE_TEXT: &str = "squad daemon not reachable";

const RECONNECT_INITIAL: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// A live connection to the daemon's resident Squad tab set.
pub struct SquadLink {
    /// A frontend of the resident instance that presents every engine tab.
    pub backend: Arc<dyn InstanceBackend>,
    /// The daemon's task API, for the dashboard.
    pub gateway: Arc<dyn TaskGateway>,
}

#[derive(Debug, thiserror::Error)]
pub enum SquadConnectError {
    #[error("the daemon's squad feature is disabled")]
    Disabled,
    #[error("{0}")]
    Other(String),
}

impl From<String> for SquadConnectError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// How the TUI reaches the resident Squad tab set. Production connects to
/// the running daemon (`tui::mod`); tests supply their own.
pub trait SquadConnector: Send + Sync {
    /// Whether the daemon runs. Starts nothing.
    fn daemon_running(&self) -> bool;
    /// Connect to the running daemon's resident tab set. Blocking; starts
    /// nothing.
    fn connect(&self) -> Result<SquadLink, SquadConnectError>;
}

/// The Squad pseudo-project's state in this TUI.
pub struct SquadProject {
    /// The dashboard's task grid state (one per TUI).
    pub dashboard: SquadTabState,
    /// The dashboard tab's session, once the tab exists.
    pub dashboard_session: Option<SessionId>,
    /// Local command session for the dashboard's task editor when the ordinary instance is remote.
    dashboard_backend: Option<Arc<dyn InstanceBackend>>,
    last_session: Option<SessionId>,
    previous_project_session: Option<SessionId>,
    pub status: SquadEntryStatus,
    connector: Option<Arc<dyn SquadConnector>>,
    link: Option<SquadLink>,
    pending: Option<Receiver<Result<SquadLink, SquadConnectError>>>,
    /// Explicit entry while discovery is pending. Passive discovery never
    /// enables a feature or presents a startup confirmation.
    entry_request: Option<bool>,
    /// A daemon start the user confirmed (or bare `awman squad` asked for).
    startup: Option<Receiver<SquadStartupResult>>,
    retry_at: Option<Instant>,
    backoff: Duration,
    content_revision: Option<u64>,
    dashboard_was_active: bool,
    action_results: Vec<Receiver<Result<String, crate::command::error::CommandError>>>,
    /// Open task editors by the tab whose command drives them: the dashboard
    /// for `n`, `e` and Ctrl-T, or the tab whose command box named one. Kept
    /// here so a draft survives every round trip to its command and the
    /// dialogs that command raises in between.
    task_editors: HashMap<SessionId, SquadTaskEditor>,
}

impl Default for SquadProject {
    fn default() -> Self {
        Self {
            dashboard: SquadTabState::new(),
            dashboard_session: None,
            dashboard_backend: None,
            last_session: None,
            previous_project_session: None,
            status: SquadEntryStatus::Unknown,
            connector: None,
            link: None,
            pending: None,
            entry_request: None,
            startup: None,
            retry_at: None,
            backoff: RECONNECT_INITIAL,
            content_revision: None,
            dashboard_was_active: false,
            action_results: Vec::new(),
            task_editors: HashMap::new(),
        }
    }
}

impl SquadProject {
    pub fn set_dashboard_backend(&mut self, backend: Option<Arc<dyn InstanceBackend>>) {
        self.dashboard_backend = backend;
    }

    /// Install how this TUI reaches the daemon.
    pub fn set_connector(&mut self, connector: Arc<dyn SquadConnector>) {
        self.connector = Some(connector);
    }

    /// The dashboard and sidebar share the task list and connection status.
    pub fn health(&self) -> crate::engine::squad::SquadHealth {
        use crate::engine::squad::{SquadHealth, SquadSupervisor};
        match &self.status {
            SquadEntryStatus::Unknown => SquadHealth::Unknown,
            SquadEntryStatus::DaemonNotRunning => SquadHealth::NotRunning,
            SquadEntryStatus::Connecting | SquadEntryStatus::Disconnected { .. } => {
                SquadHealth::Unreachable
            }
            SquadEntryStatus::Connected => {
                self.dashboard
                    .snapshot
                    .lock()
                    .map_or(SquadHealth::Unreachable, |snapshot| {
                        if !snapshot.loaded {
                            SquadHealth::Unknown
                        } else {
                            SquadSupervisor::health_of_running(
                                (!snapshot.list_failed).then_some(snapshot.tasks.as_slice()),
                            )
                        }
                    })
            }
        }
    }

    /// The resident tab set's frontend, while connected.
    pub fn backend(&self) -> Option<&Arc<dyn InstanceBackend>> {
        self.link.as_ref().map(|link| &link.backend)
    }

    pub fn connected(&self) -> bool {
        self.link.is_some()
    }

    /// A daemon start is in flight.
    pub fn starting(&self) -> bool {
        self.startup.is_some()
    }
}

impl App {
    pub fn squad_selected(&self) -> bool {
        self.projects.squad_selected
    }

    /// Whether `tab` is the Squad dashboard.
    pub fn is_dashboard(&self, tab: &Tab) -> bool {
        self.squad.dashboard_session == Some(tab.session_id)
    }

    /// The text inside `tab`'s cell of the tab bar. Dashboard actions run as
    /// commands, but the dashboard's tab always represents the grid.
    pub fn tab_cell_label(&self, tab: &Tab, width: u16, active: bool) -> String {
        if self.is_dashboard(tab) {
            crate::frontend::render_helpers::truncate_display(
                "dashboard",
                width.saturating_sub(4) as usize,
            )
        } else {
            tab.tab_subcommand_label(width, active)
        }
    }

    /// Whether `tab` is outside the user's own projects: the Squad group's
    /// dashboard and task tabs.
    pub fn outside_projects(&self, tab: &Tab) -> bool {
        tab.host == TabHost::Shared || self.is_dashboard(tab)
    }

    /// The active tab is the dashboard showing its task grid: the command
    /// box is inactive and the grid holds focus. A command running in the
    /// dashboard (the task editor) keeps the grid; a viewer or container
    /// window there shows the ordinary tab view instead.
    pub fn dashboard_active(&self) -> bool {
        let tab = self.active_tab();
        self.is_dashboard(tab) && tab.container_slots.is_empty() && tab.viewer.is_none()
    }

    /// The dashboard state, when the active tab is the dashboard.
    pub fn active_dashboard(&self) -> Option<&SquadTabState> {
        self.is_dashboard(self.active_tab())
            .then_some(&self.squad.dashboard)
    }

    pub fn active_dashboard_mut(&mut self) -> Option<&mut SquadTabState> {
        if self.is_dashboard(self.active_tab()) {
            Some(&mut self.squad.dashboard)
        } else {
            None
        }
    }

    /// The command box text for a tab that takes no typed commands.
    pub fn inactive_command_box_text(&self) -> Option<&'static str> {
        if self.dashboard_active() {
            Some(DASHBOARD_COMMAND_BOX_TEXT)
        } else if !self.active_tab().submittable {
            Some("  This tab runs its own workflow; it takes no commands")
        } else {
            None
        }
    }

    /// The instance a tab view presents, when it is reachable.
    pub fn backend_of(&self, tab: &Tab) -> Option<Arc<dyn InstanceBackend>> {
        if let Some(backend) = self.owner_views.backend(tab.session_id) {
            return Some(backend);
        }
        if self.is_dashboard(tab) {
            if let Some(backend) = &self.squad.dashboard_backend {
                return Some(backend.clone());
            }
        }
        match tab.host {
            TabHost::Own | TabHost::View => Some(self.backend.clone()),
            TabHost::Shared => self.squad.backend().cloned(),
        }
    }

    /// The engine's id for a tab view, on whichever instance holds it.
    pub fn engine_tab_id(&self, tab: &Tab) -> Option<TabId> {
        if let Some(backend) = self.owner_views.backend(tab.session_id) {
            return backend.tab_id(&tab.session_id);
        }
        match tab.host {
            TabHost::Own | TabHost::View => self.backend.tab_id(&tab.session_id),
            TabHost::Shared => tab.engine_tab_id.clone(),
        }
    }

    /// Indices of the Squad group in tab-bar order: the dashboard, then the
    /// task tabs in the daemon's order (a tab the order does not name yet
    /// goes last, in arrival order).
    pub(crate) fn squad_tab_indices(&self) -> Vec<usize> {
        let order = self
            .squad
            .backend()
            .and_then(|backend| backend.engine_tab_order())
            .map(|order| order.tabs)
            .unwrap_or_default();
        let mut indices: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| self.outside_projects(tab))
            .map(|(index, _)| index)
            .collect();
        indices.sort_by_key(|index| {
            let tab = &self.tabs[*index];
            if self.is_dashboard(tab) {
                return (0, 0);
            }
            let position = tab
                .engine_tab_id
                .as_ref()
                .and_then(|id| order.iter().position(|known| known == id))
                .unwrap_or(usize::MAX);
            (1, position)
        });
        indices
    }

    /// Show the Squad group, connecting to the daemon when needed. `ask`
    /// offers the start-the-daemon confirmation when it is not running;
    /// without it (bare `awman squad`) the daemon is started directly.
    pub fn enter_squad_project(&mut self, ask: bool) {
        if !self.squad_selected() {
            self.squad.previous_project_session = Some(self.active_tab().session_id);
        }
        let Some(dashboard) = self.ensure_dashboard_tab() else {
            return;
        };
        self.projects.squad_selected = true;
        let visible = self.squad_tab_indices();
        if !visible.contains(&self.active_tab) {
            self.active_tab = visible
                .iter()
                .copied()
                .find(|index| Some(self.tabs[*index].session_id) == self.squad.last_session)
                .unwrap_or(dashboard);
        }
        self.focus = Focus::ExecutionWindow;
        self.needs_redraw = true;
        if self.squad.connected() || self.squad.starting() {
            return;
        }
        self.squad.entry_request = Some(ask);
        if self.squad.pending.is_some() {
            return;
        }
        let running = self
            .squad
            .connector
            .as_ref()
            .is_some_and(|connector| connector.daemon_running());
        if running {
            self.begin_squad_connect();
        } else if ask {
            self.squad.entry_request = None;
            self.offer_squad_start();
        } else {
            self.squad.entry_request = None;
            self.start_squad_daemon();
        }
    }

    pub(crate) fn leave_squad_project(&mut self) {
        if self.squad_selected() {
            self.squad.last_session = Some(self.active_tab().session_id);
            self.projects.squad_selected = false;
            self.squad.entry_request = None;
            self.refresh_project_projection();
        }
    }

    pub(crate) fn decline_squad_start(&mut self) {
        self.active_dialog = None;
        self.leave_squad_project();
        if let Some(previous) = self.squad.previous_project_session.take() {
            if let Some(index) = self
                .visible_tab_indices()
                .into_iter()
                .find(|index| self.tabs[*index].session_id == previous)
            {
                self.active_tab = index;
            }
        }
        self.status_bar.notice = Some("Squad was not enabled or started.".into());
        self.needs_redraw = true;
    }

    /// Merge the resident order and the presenter's focus/attention into the
    /// ordinary sidebar projection for the pseudo-project entry.
    pub(crate) fn squad_projection(&self) -> SquadEntry {
        let tabs = self
            .squad
            .backend()
            .and_then(|backend| backend.engine_tab_order())
            .map(|order| order.tabs)
            .unwrap_or_default();
        let session = if self.squad_selected() {
            self.tabs.get(self.active_tab).map(|tab| tab.session_id)
        } else {
            self.squad.last_session
        };
        let last_tab = self
            .tabs
            .iter()
            .find(|tab| Some(tab.session_id) == session)
            .and_then(|tab| {
                if self.is_dashboard(tab) {
                    tabs.first().cloned()
                } else {
                    tab.engine_tab_id.clone()
                }
            });
        let attention = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(index, tab)| {
                self.outside_projects(tab)
                    && (tab.stuck
                        || self.pending_dialog_requests.contains_key(&tab.session_id)
                        || self.squad.task_editors.contains_key(&tab.session_id)
                        || (*index == self.active_tab && self.command_dialog_active))
            })
            .count() as u32;
        SquadEntry {
            status: self.squad.status.clone(),
            tabs,
            last_tab,
            attention,
        }
    }

    /// Connect in the background when the daemon already runs (TUI start).
    /// Never starts a daemon and never asks.
    pub fn discover_squad(&mut self) {
        let running = self
            .squad
            .connector
            .as_ref()
            .is_some_and(|connector| connector.daemon_running());
        if running {
            if self.ensure_dashboard_tab().is_some() {
                self.begin_squad_connect();
            }
        } else {
            self.squad.status = SquadEntryStatus::DaemonNotRunning;
            self.schedule_squad_retry();
        }
    }

    /// The existing confirmation before enabling squad in config or
    /// starting the daemon.
    fn offer_squad_start(&mut self) {
        let backend = self
            .squad
            .dashboard_backend
            .as_ref()
            .unwrap_or(&self.backend)
            .clone();
        if let Err(error) = backend.squad_admission() {
            self.report_squad_failure(&error.to_string());
            return;
        }
        let enable_config = match backend.squad_enabled_in_config() {
            Ok(enabled) => !enabled,
            Err(error) => {
                self.status_bar.text = format!("could not read squad config: {error}");
                return;
            }
        };
        let start_daemon = match backend.squad_daemon_is_running() {
            Ok(running) => !running,
            Err(error) => {
                self.report_squad_failure(&error.to_string());
                return;
            }
        };
        if !enable_config && !start_daemon {
            self.begin_squad_connect();
            return;
        }
        self.active_dialog = Some(Dialog::SquadStartConfirm {
            enable_config,
            start_daemon,
        });
        self.needs_redraw = true;
    }

    /// Enable squad and start (or reach) the daemon on the runtime, then
    /// connect. `y` on the confirmation and bare `awman squad` land here.
    pub fn start_squad_daemon(&mut self) {
        if self.squad.starting() {
            return;
        }
        let backend = self
            .squad
            .dashboard_backend
            .as_ref()
            .unwrap_or(&self.backend)
            .clone();
        if let Err(error) = backend.squad_admission() {
            self.report_squad_failure(&error.to_string());
            return;
        }
        self.squad.status = SquadEntryStatus::Connecting;
        self.squad.startup = Some(backend.start_squad_gateway());
        self.active_dialog = Some(Dialog::Loading {
            title: "Starting squad".to_string(),
        });
        self.needs_redraw = true;
    }

    fn begin_squad_connect(&mut self) {
        let Some(connector) = self.squad.connector.clone() else {
            self.squad.status = SquadEntryStatus::Disconnected {
                reason: "no daemon connection is available".into(),
            };
            return;
        };
        if self.squad.pending.is_some() {
            return;
        }
        self.squad.status = SquadEntryStatus::Connecting;
        let (tx, rx) = std::sync::mpsc::channel();
        self.squad.pending = Some(rx);
        self.runtime_handle.spawn_blocking(move || {
            let _ = tx.send(connector.connect());
        });
    }

    /// Create the pinned dashboard tab once. Its session is rooted at the
    /// squad storage root; dashboard actions run in it through the TUI's
    /// own instance.
    fn ensure_dashboard_tab(&mut self) -> Option<usize> {
        if let Some(index) = self.tabs.iter().position(|tab| self.is_dashboard(tab)) {
            return Some(index);
        }
        let env = self.active_tab().session.env().clone();
        let session = match Session::open_squad_root(&env) {
            Ok(session) => session,
            Err(error) => {
                self.report_squad_failure(&format!("failed to open the squad dashboard: {error}"));
                return None;
            }
        };
        self.squad.dashboard_session = Some(session.id());
        let mut tab = Tab::new_pinned(
            session,
            DASHBOARD_LABEL.to_string(),
            DASHBOARD_CLOSE_REFUSAL.to_string(),
        );
        // Dashboard actions use the ordinary command path, but the tab's
        // label continues to describe the grid rather than that command.
        tab.subcommand_label_override = Some("dashboard".into());
        self.tabs.push(tab);
        Some(self.tabs.len() - 1)
    }

    fn report_squad_failure(&mut self, message: &str) {
        self.status_bar.text = message.to_string();
        self.active_dialog = Some(Dialog::Notice {
            title: "could not open squad".to_string(),
            body: message.to_string(),
        });
        self.needs_redraw = true;
    }

    /// Run a dashboard action in the dashboard tab (focusing it), whichever
    /// Squad tab was active: Ctrl-T in a task tab starts a task the same way
    /// as `n` on the grid.
    pub fn cancel_dashboard_run(&mut self, run_id: crate::data::ids::RunId) {
        let Some(link) = &self.squad.link else {
            self.status_bar.notice = Some(UNREACHABLE_TEXT.into());
            return;
        };
        let gateway = link.gateway.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.squad.action_results.push(rx);
        self.runtime_handle.spawn(async move {
            let _ = tx.send(
                gateway
                    .cancel_run_id(&run_id)
                    .await
                    .map(|_| "Run cancellation requested".into()),
            );
        });
    }

    pub fn mutate_dashboard_task(
        &mut self,
        task_id: crate::data::ids::TaskId,
        action: crate::command::dispatch::FrontendAction,
    ) {
        let Some(link) = &self.squad.link else {
            self.status_bar.notice = Some(UNREACHABLE_TEXT.into());
            return;
        };
        let gateway = link.gateway.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.squad.action_results.push(rx);
        self.runtime_handle.spawn(async move {
            let _ = tx.send(
                gateway
                    .task_action_by_id(&task_id, action)
                    .await
                    .map(|_| "Task updated".into()),
            );
        });
    }

    pub fn spawn_in_dashboard(
        &mut self,
        parsed: crate::command::dispatch::parsed_input::ParsedCommandBoxInput,
    ) {
        let Some(index) = self.ensure_dashboard_tab() else {
            return;
        };
        self.active_tab = index;
        // An open editor holds a draft; show it rather than replace it.
        if self.task_editor().is_none() {
            self.spawn_command(parsed);
        }
    }

    // ── Task editor ──────────────────────────────────────────────────────

    /// The task editor open in the active tab.
    pub fn task_editor(&self) -> Option<&SquadTaskEditor> {
        self.squad.task_editors.get(&self.active_tab().session_id)
    }

    /// Keep the active draft accessible before the TUI acknowledges loss of
    /// its primary engine. The editor's own command has its own lifecycle.
    pub(crate) fn keep_task_editor_on_engine_loss(&mut self, reason: &str) -> bool {
        let session = self.active_tab().session_id;
        let Some(editor) = self.squad.task_editors.get_mut(&session) else {
            return false;
        };
        if !editor.has_unsaved() {
            return false;
        }
        editor.notice = Some(format!(
            "The awman engine is unavailable ({}). Your draft is kept.",
            crate::frontend::render_helpers::terminal_safe_line(reason)
        ));
        self.needs_redraw = true;
        true
    }

    /// The command in the active tab sent the editor's next view.
    pub(crate) fn show_task_editor(&mut self, view: TaskEditorView) {
        // A view left behind by a command that already ended has nobody to
        // answer; `tick_task_editors` reports the loss instead.
        if self.active_tab().command_result_rx.is_none() {
            return;
        }
        let session = self.active_tab().session_id;
        if let Some(editor) = self.squad.task_editors.get_mut(&session) {
            // The initial view has no focus. Every reply to an editor action
            // in flight does, since preview and prerequisite decisions carry
            // focus, and saving requires a preview. A new opening view here
            // belongs to a replacement command, not the outstanding answer.
            if view.focus.is_none() && editor.awaiting_view() {
                editor.lose("the editor command was replaced");
            }
            if editor.has_unsaved()
                && (editor.baseline.target != view.baseline.target || editor.lost_create_save())
            {
                if !matches!(editor.link, Link::Lost(_)) {
                    editor.lose("another task editor was opened in this tab");
                }
                self.pending_dialog_requests
                    .insert(session, DialogRequest::SquadTaskEditor(Box::new(view)));
                self.needs_redraw = true;
                return;
            }
        }
        match self.squad.task_editors.get_mut(&session) {
            Some(editor)
                if editor.baseline.target == view.baseline.target && !editor.lost_create_save() =>
            {
                editor.apply_view(view)
            }
            _ => {
                self.squad
                    .task_editors
                    .insert(session, SquadTaskEditor::new(view));
            }
        }
        self.needs_redraw = true;
    }

    /// Another frontend answered the command that drives this tab's editor.
    pub(crate) fn task_editor_answered_elsewhere(&mut self, session: SessionId) {
        if let Some(editor) = self.squad.task_editors.get_mut(&session) {
            editor.answered_elsewhere();
        }
    }

    pub(crate) fn paste_task_editor(&mut self, text: &str) {
        if self.active_dialog.is_some() || self.project_modal() || self.projects.highlight.is_some()
        {
            return;
        }
        let session = self.active_tab().session_id;
        if let Some(editor) = self.squad.task_editors.get_mut(&session) {
            editor.paste(text);
            self.needs_redraw = true;
        }
    }

    /// The editor owns every key while it is on screen. The dialogs its
    /// command raises (the prerequisite questions) and the sidebar come first.
    pub fn intercept_task_editor_key(&mut self, key: crossterm::event::KeyEvent) -> bool {
        if self.active_dialog.is_some() || self.project_modal() || self.projects.highlight.is_some()
        {
            return false;
        }
        let session = self.active_tab().session_id;
        let Some(editor) = self.squad.task_editors.get_mut(&session) else {
            return false;
        };
        self.needs_redraw = true;
        match editor.key(key) {
            EditorEvent::None => {}
            EditorEvent::Answer(action) => {
                self.send_dialog_response(DialogResponse::SquadTaskEditor(action))
            }
            EditorEvent::Close => {
                // Without a live command there is nobody to tell.
                let live = editor.link == Link::Live;
                self.squad.task_editors.remove(&session);
                if live {
                    self.send_dialog_response(DialogResponse::SquadTaskEditor(
                        TaskEditorAction::Close,
                    ));
                }
            }
            EditorEvent::Interrupt => self.active_tab().shared.command_cancel.cancel(),
            EditorEvent::Reopen => {
                use crate::command::dispatch::FrontendAction;
                let parsed = match &editor.baseline.target {
                    TaskEditorTarget::New => self
                        .catalogue
                        .action_input(FrontendAction::NewSquadTask, None),
                    TaskEditorTarget::Existing { task_id } => self
                        .catalogue
                        .action_input(FrontendAction::EditSquadTask, Some(task_id.as_str())),
                };
                self.pending_dialog_requests.remove(&session);
                self.spawn_command(parsed);
                if self.active_tab().command_result_rx.is_none() {
                    let reason = self.status_bar.text.clone();
                    if let Some(editor) = self.squad.task_editors.get_mut(&session) {
                        editor.lose(&reason);
                    }
                }
            }
        }
        true
    }

    /// Close an editor whose command saved the task, and keep one whose
    /// command ended any other way, with its draft and the reason.
    pub(crate) fn tick_task_editors(&mut self) {
        use crate::frontend::tui::tabs::ExecutionPhase;
        if self.squad.task_editors.is_empty() {
            return;
        }
        let mut saved = Vec::new();
        self.squad.task_editors.retain(|session, editor| {
            let Some(tab) = self.tabs.iter().find(|tab| tab.session_id == *session) else {
                return false;
            };
            if tab.command_result_rx.is_some() || matches!(editor.link, Link::Lost(_)) {
                return true;
            }
            self.needs_redraw = true;
            match &tab.execution_phase {
                // The editor's command succeeds only with a saved task.
                ExecutionPhase::Done { exit_code: 0, .. } => {
                    if editor.requested_save() {
                        saved.push(editor.task_name().to_owned());
                        return false;
                    }
                    // Another frontend can answer a shared command dialog.
                    // Preserve local edits that never reached that save.
                    if !editor.has_unsaved() {
                        return false;
                    }
                    editor.command_saved_elsewhere();
                }
                ExecutionPhase::Error { message, .. } => editor.lose(message),
                _ => editor.lose("the command ended"),
            }
            true
        });
        for name in saved {
            self.status_bar.notice = Some(format!("Task {name} was saved."));
            self.squad.dashboard.poll_wake.notify_one();
        }
    }

    // ── Per tick ─────────────────────────────────────────────────────────

    /// One tick of the Squad connection: a finished daemon start or connect,
    /// the reconnect timer, engine events, engine facts and the dashboard's
    /// refresh hints.
    pub(crate) fn tick_squad_project(&mut self) {
        self.squad.action_results.retain(|rx| match rx.try_recv() {
            Ok(result) => {
                self.status_bar.notice = Some(match result {
                    Ok(message) => message,
                    Err(error) => error.to_string(),
                });
                false
            }
            Err(TryRecvError::Disconnected) => false,
            Err(TryRecvError::Empty) => true,
        });

        self.poll_squad_startup();
        self.poll_squad_connect();
        if self.squad.link.is_none()
            && self.squad.pending.is_none()
            && self.squad.startup.is_none()
            && self.squad.retry_at.is_some_and(|at| Instant::now() >= at)
        {
            self.squad.retry_at = None;
            self.discover_squad();
        }
        if let Some(backend) = self.squad.backend().cloned() {
            if let Err(loss) = backend.health() {
                self.drop_squad_link(&loss);
            } else {
                for event in backend.poll() {
                    self.apply_squad_event(event);
                }
                self.refresh_shared_tab_facts(&backend);
                if let Some(order) = backend.engine_tab_order() {
                    if self.squad.content_revision != Some(order.content_revision) {
                        self.squad.content_revision = Some(order.content_revision);
                        self.squad.dashboard.poll_wake.notify_one();
                    }
                }
            }
        }
        self.publish_dashboard_focus();
    }

    fn poll_squad_startup(&mut self) {
        let Some(rx) = self.squad.startup.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(SquadStartError::Other(
                "squad daemon startup was interrupted".to_string(),
            )),
        };
        self.squad.startup = None;
        if matches!(self.active_dialog, Some(Dialog::Loading { .. })) {
            self.active_dialog = None;
        }
        self.needs_redraw = true;
        match result {
            Ok(_) => self.begin_squad_connect(),
            Err(error) => {
                self.squad.status = SquadEntryStatus::DaemonNotRunning;
                self.report_squad_failure(&error.to_string());
                // Another frontend may have started the daemon at the same time.
                self.schedule_squad_retry();
            }
        }
    }

    fn poll_squad_connect(&mut self) {
        let Some(rx) = self.squad.pending.as_ref() else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(SquadConnectError::Other(
                "the squad connection attempt ended".into(),
            )),
        };
        self.squad.pending = None;
        let entry_request = self.squad.entry_request.take();
        self.needs_redraw = true;
        match result {
            Ok(link) => {
                if self.ensure_dashboard_tab().is_some() {
                    self.install_squad_link(link);
                } else {
                    self.schedule_squad_retry();
                }
            }
            Err(error) => {
                let disabled = matches!(error, SquadConnectError::Disabled);
                let reason = error.to_string();
                self.squad.dashboard.mark_unreachable(UNREACHABLE_TEXT);
                self.squad.status = if self
                    .squad
                    .connector
                    .as_ref()
                    .is_some_and(|connector| connector.daemon_running())
                {
                    SquadEntryStatus::Disconnected {
                        reason: reason.clone(),
                    }
                } else {
                    SquadEntryStatus::DaemonNotRunning
                };
                self.schedule_squad_retry();
                if self.squad_selected() {
                    self.status_bar.text = format!("{UNREACHABLE_TEXT}: {reason}");
                    let backend = self
                        .squad
                        .dashboard_backend
                        .as_ref()
                        .unwrap_or(&self.backend);
                    let needs_start =
                        matches!(self.squad.status, SquadEntryStatus::DaemonNotRunning)
                            || (disabled
                                && backend
                                    .squad_enabled_in_config()
                                    .is_ok_and(|enabled| !enabled));
                    if let Some(ask) = entry_request.filter(|_| needs_start) {
                        if ask {
                            self.offer_squad_start();
                        } else {
                            self.start_squad_daemon();
                        }
                    }
                }
            }
        }
    }

    fn install_squad_link(&mut self, link: SquadLink) {
        self.squad.status = SquadEntryStatus::Connected;
        if self
            .status_bar
            .notice
            .as_ref()
            .is_some_and(|notice| notice.starts_with(UNREACHABLE_TEXT))
        {
            self.status_bar.notice = None;
        }
        self.squad.backoff = RECONNECT_INITIAL;
        self.squad.retry_at = None;
        self.squad.content_revision = None;
        // Dashboard actions dispatched in this TUI reach the same daemon.
        self.backend.set_squad_gateway(link.gateway.clone());
        if let Some(backend) = &self.squad.dashboard_backend {
            backend.set_squad_gateway(link.gateway.clone());
        }
        let _guard = self.runtime_handle.enter();
        self.squad.dashboard.stop_poll();
        let poller = crate::frontend::tui::squad_poll::SquadTaskPoller::new(
            link.gateway.clone(),
            &self.squad.dashboard,
        );
        let handle = poller.start(self.squad.dashboard.cancel.clone());
        self.squad.dashboard.set_poll_handle(handle);
        self.squad.dashboard.mark_reachable();
        self.squad.link = Some(link);
    }

    fn schedule_squad_retry(&mut self) {
        self.squad.retry_at = Some(Instant::now() + self.squad.backoff);
        self.squad.backoff = (self.squad.backoff * 2).min(RECONNECT_MAX);
    }

    /// The daemon went away: its tabs must not look live. Drop them, mark
    /// the dashboard stale and keep trying in the background. The TUI's own
    /// projects are untouched.
    fn drop_squad_link(&mut self, loss: &BackendLoss) {
        self.squad.link = None;
        self.squad.dashboard.stop_poll();
        let reason = loss.to_string();
        let shared: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|tab| tab.host == TabHost::Shared)
            .filter_map(|tab| tab.engine_tab_id.clone())
            .collect();
        for tab_id in shared {
            self.remove_shared_tab(&tab_id);
        }
        self.squad.dashboard.mark_unreachable(UNREACHABLE_TEXT);
        self.squad.status = SquadEntryStatus::Disconnected {
            reason: reason.clone(),
        };
        self.status_bar.notice = Some(format!("{UNREACHABLE_TEXT}: {reason}"));
        self.status_bar.text = format!("{UNREACHABLE_TEXT}: {reason}");
        self.schedule_squad_retry();
        self.needs_redraw = true;
    }

    fn apply_squad_event(&mut self, event: BackendEvent) {
        match event {
            BackendEvent::TabOpenedByEngine { tab_id } => self.adopt_engine_tab(&tab_id),
            BackendEvent::TabClosedByEngine { tab_id, .. } => {
                self.remove_shared_tab(&tab_id);
            }
            BackendEvent::DialogClosed { tab_id, .. } => {
                if let Some(index) = self.shared_tab_index(&tab_id) {
                    crate::frontend::tui::remote_tab::RemoteTabView::drop_dialog_at(self, index);
                }
            }
            BackendEvent::Notice { text, .. } => {
                self.status_bar.notice = Some(text);
                self.needs_redraw = true;
            }
            BackendEvent::Detached(reason) => {
                self.drop_squad_link(&BackendLoss::Detached(reason));
            }
            BackendEvent::SlotStats {
                tab_id,
                slot,
                stats,
            } => {
                if let Some(index) = self.shared_tab_index(&tab_id) {
                    crate::frontend::tui::remote_tab::record_slot_stats(
                        &mut self.tabs[index],
                        &slot,
                        stats,
                    );
                    self.needs_redraw = true;
                }
            }
            BackendEvent::UiAck { .. }
            | BackendEvent::Annotations { .. }
            | BackendEvent::FrontendAttached(_)
            | BackendEvent::FrontendDetached { .. } => {}
        }
    }

    /// Present a tab the daemon opened: in the background, never moving
    /// focus. The daemon's own dashboard tab is not drawn (this TUI's
    /// dashboard is); its close text is adopted.
    fn adopt_engine_tab(&mut self, tab_id: &TabId) {
        let Some(backend) = self.squad.backend().cloned() else {
            return;
        };
        if self.shared_tab_index(tab_id).is_some() {
            return;
        }
        let Some(engine) = backend.claim_engine_tab(tab_id) else {
            return;
        };
        if engine.facts.kind == TabKindWire::Dashboard {
            if let Some(index) = self.tabs.iter().position(|tab| self.is_dashboard(tab)) {
                if let Some(text) = engine.facts.close_refusal.clone() {
                    self.tabs[index].close_refusal = Some(text);
                }
            }
            return;
        }
        let (tab, startup) = Tab::from_engine(engine);
        let active = self.active_tab;
        self.tabs.push(tab);
        let index = self.tabs.len() - 1;
        let size = App::new_tab_pty_size();
        self.bind_startup(index, startup, size);
        self.active_tab = active;
        self.needs_redraw = true;
    }

    fn shared_tab_index(&self, tab_id: &TabId) -> Option<usize> {
        self.tabs.iter().position(|tab| {
            tab.host == TabHost::Shared && tab.engine_tab_id.as_ref() == Some(tab_id)
        })
    }

    /// Remove a shared tab's view (the engine closed it, or the connection
    /// is gone). Focus stays where it was, or moves to the next Squad tab
    /// when the removed tab was the active one.
    fn remove_shared_tab(&mut self, tab_id: &TabId) {
        let Some(index) = self.shared_tab_index(tab_id) else {
            return;
        };
        self.pending_dialog_requests
            .remove(&self.tabs[index].session_id);
        if index == self.active_tab
            && (self.command_dialog_active
                || matches!(
                    self.active_dialog,
                    Some(
                        Dialog::TabClosing(_)
                            | Dialog::WorkflowYoloCountdown(_)
                            | Dialog::WorkflowCancelConfirm
                            | Dialog::CloseTabConfirm
                    )
                ))
        {
            self.active_dialog = None;
            self.command_dialog_active = false;
            self.command_dialog_deadline = None;
        }
        let was_active = index == self.active_tab;
        self.tabs.remove(index);
        if self.active_tab > index || self.active_tab >= self.tabs.len() {
            self.active_tab = self.active_tab.saturating_sub(1);
        }
        if was_active && self.squad_selected() {
            if let Some(dashboard) = self.tabs.iter().position(|tab| self.is_dashboard(tab)) {
                self.active_tab = dashboard;
            }
        }
        self.last_active_tab = self.last_active_tab.min(self.tabs.len().saturating_sub(1));
        self.needs_redraw = true;
    }

    fn refresh_shared_tab_facts(&mut self, backend: &Arc<dyn InstanceBackend>) {
        for tab in self
            .tabs
            .iter_mut()
            .filter(|tab| tab.host == TabHost::Shared)
        {
            if let Some(facts) = backend.engine_tab_facts(&tab.session_id) {
                if tab.closing != facts.closing {
                    self.needs_redraw = true;
                }
                tab.apply_engine_facts(&facts);
            }
        }
    }

    /// The dashboard's poller fetches only while the dashboard is on screen;
    /// it is woken when the dashboard comes back into view.
    fn publish_dashboard_focus(&mut self) {
        let active = self.active_dashboard().is_some();
        let state = &self.squad.dashboard;
        state
            .focused
            .store(active, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut selected) = state.poll_selected.lock() {
            let next = match &self.active_dialog {
                Some(Dialog::SquadTaskDetail(detail)) if active => Some(detail.name.clone()),
                Some(Dialog::SquadTaskHistory(history)) if active => Some(history.name.clone()),
                _ => state.selected_name(),
            };
            if *selected != next {
                *selected = next;
                state.poll_wake.notify_one();
            }
        }
        if active && !self.squad.dashboard_was_active {
            state.poll_wake.notify_one();
        }
        self.squad.dashboard_was_active = active;
    }
}
