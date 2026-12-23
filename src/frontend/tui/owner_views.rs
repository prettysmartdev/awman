//! A generic attach command can resolve the authoritative instance tab.
//! Present that tab through a scoped secondary backend. The source tab
//! remains available, and only the secondary connection is owned here.
use std::collections::HashMap;
use std::sync::{mpsc, Arc};

use tokio_util::sync::CancellationToken;

use crate::command::instance::backend::{BackendEvent, InstanceBackend};
use crate::command::instance::remote::{RemoteInstanceBackend, RemoteOpen};
use crate::data::frontend_protocol::{FrontendAccess, FrontendRole, ViewScope};
use crate::data::session::{Session, SessionId};
use crate::data::terminal::WorkflowOwnerView;
use crate::engine::remote::local::{discover, LocalEndpoint};

use super::app::{App, Focus};
use super::tabs::{ExecutionPhase, Tab, TabHost};
use super::viewer::ViewerSession;

#[async_trait::async_trait]
pub trait OwnerViewConnector: Send + Sync {
    async fn connect(
        &self,
        request: &WorkflowOwnerView,
        session: &Session,
    ) -> Result<Arc<dyn InstanceBackend>, String>;
}

struct LocalConnector;

#[async_trait::async_trait]
impl OwnerViewConnector for LocalConnector {
    async fn connect(
        &self,
        request: &WorkflowOwnerView,
        session: &Session,
    ) -> Result<Arc<dyn InstanceBackend>, String> {
        let paths = crate::data::fs::DataPaths::from_env(session.env())
            .map_err(|error| error.to_string())?;
        let endpoint = discover(&paths.daemon())
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "the workflow's daemon is not running".to_string())?;
        connect_at(&endpoint, request, session).await
    }
}

/// Use the same secondary connection and snapshot restoration as other
/// instance views, with the tab identity pinned by AttachCommand.
pub async fn connect_at(
    endpoint: &LocalEndpoint,
    request: &WorkflowOwnerView,
    session: &Session,
) -> Result<Arc<dyn InstanceBackend>, String> {
    let mut hello = super::hello(
        session,
        FrontendRole::Secondary,
        request.annotations.clone(),
        Some(ViewScope::Tab(request.tab_id.clone())),
    );
    hello.env = session.env().to_hello_env();
    hello.access = if request.read_only {
        FrontendAccess::ReadOnly
    } else {
        FrontendAccess::Control
    };
    let open = RemoteOpen::secondary(
        endpoint,
        request.instance_id.clone(),
        hello,
        session.env().clone(),
        crate::command::dispatch::catalogue::CommandCatalogue::get(),
    )
    .presenting_engine_tabs();
    let backend = RemoteInstanceBackend::connect(open)
        .await
        .map_err(|error| error.to_string())?;
    Ok(backend)
}

struct Opening {
    source: SessionId,
    request: WorkflowOwnerView,
    cancel: CancellationToken,
    result: mpsc::Receiver<Result<Arc<dyn InstanceBackend>, String>>,
}

struct View {
    source: SessionId,
    backend: Arc<dyn InstanceBackend>,
    read_only: bool,
}

pub struct OwnerViews {
    connector: Arc<dyn OwnerViewConnector>,
    opening: Vec<Opening>,
    views: HashMap<SessionId, View>,
}

impl Default for OwnerViews {
    fn default() -> Self {
        Self {
            connector: Arc::new(LocalConnector),
            opening: Vec::new(),
            views: HashMap::new(),
        }
    }
}

impl OwnerViews {
    pub fn set_connector(&mut self, connector: Arc<dyn OwnerViewConnector>) {
        self.connector = connector;
    }

    pub(crate) fn backend(&self, session: SessionId) -> Option<Arc<dyn InstanceBackend>> {
        self.views.get(&session).map(|view| view.backend.clone())
    }

    pub(crate) fn source(&self, session: SessionId) -> Option<SessionId> {
        self.views.get(&session).map(|view| view.source)
    }

    pub(crate) fn read_only(&self, session: SessionId) -> bool {
        self.views.get(&session).is_some_and(|view| view.read_only)
    }
}

impl App {
    pub(crate) fn begin_owner_view(&mut self, index: usize, request: WorkflowOwnerView) {
        let tab = &mut self.tabs[index];
        let source = tab.session_id;
        let session = tab.session.clone();
        let cancel = tab.shared.command_cancel.clone();
        tab.viewer = Some(ViewerSession::new(request.label.clone(), cancel.clone()));
        if let Ok(mut status) = tab.shared.attach_status.lock() {
            *status = Some(crate::data::message::UserMessage {
                level: crate::data::message::MessageLevel::Info,
                text: format!("Opening workflow view for {}…", request.label),
            });
        }
        let (tx, result) = mpsc::channel();
        let connector = self.owner_views.connector.clone();
        let target = request.clone();
        let stop = cancel.clone();
        self.runtime_handle.spawn(async move {
            tokio::select! {
                _ = stop.cancelled() => {},
                outcome = connector.connect(&target, &session) => { let _ = tx.send(outcome); }
            }
        });
        self.owner_views.opening.push(Opening {
            source,
            request,
            cancel,
            result,
        });
        self.status_bar.text = "Opening workflow view…".into();
        self.needs_redraw = true;
    }

    pub(crate) fn tick_owner_views(&mut self) {
        let mut remaining = Vec::new();
        for opening in std::mem::take(&mut self.owner_views.opening) {
            let Some(index) = self
                .tabs
                .iter()
                .position(|tab| tab.session_id == opening.source)
            else {
                opening.cancel.cancel();
                continue;
            };
            if opening.cancel.is_cancelled() {
                continue;
            }
            match opening.result.try_recv() {
                Ok(result) => self.install_owner_view(index, opening.request, result),
                Err(mpsc::TryRecvError::Empty) => remaining.push(opening),
                Err(mpsc::TryRecvError::Disconnected) => self.install_owner_view(
                    index,
                    opening.request,
                    Err("the workflow connection attempt ended".into()),
                ),
            }
        }
        self.owner_views.opening = remaining;

        let connections: Vec<_> = self
            .owner_views
            .views
            .iter()
            .map(|(session, view)| (*session, view.source, view.backend.clone()))
            .collect();
        for (session, source, backend) in connections {
            if !self.tabs.iter().any(|tab| tab.session_id == source) {
                self.remove_owner_view(session, "Workflow view closed");
                continue;
            }
            if let Err(error) = backend.health() {
                self.remove_owner_view(session, &format!("Workflow view disconnected: {error}"));
                continue;
            }
            let Some(index) = self.tabs.iter().position(|tab| tab.session_id == session) else {
                self.remove_owner_view(session, "Workflow view closed");
                continue;
            };
            let id = self.tabs[index].engine_tab_id.clone();
            for event in backend.poll() {
                match event {
                    BackendEvent::TabClosedByEngine { tab_id, .. }
                        if id.as_ref() == Some(&tab_id) =>
                    {
                        self.remove_owner_view(session, "The viewed workflow has ended");
                        break;
                    }
                    BackendEvent::Detached(reason) => {
                        self.remove_owner_view(
                            session,
                            &format!("Workflow view disconnected: {reason:?}"),
                        );
                        break;
                    }
                    BackendEvent::DialogClosed { tab_id, .. } if id.as_ref() == Some(&tab_id) => {
                        super::remote_tab::RemoteTabView::drop_dialog_at(self, index);
                    }
                    BackendEvent::SlotStats {
                        tab_id,
                        slot,
                        stats,
                    } if id.as_ref() == Some(&tab_id) => {
                        self.needs_redraw |= super::remote_tab::record_slot_stats(
                            &mut self.tabs[index],
                            &slot,
                            stats,
                        );
                    }
                    BackendEvent::Notice { text, .. } => {
                        self.status_bar.notice = Some(text);
                        self.needs_redraw = true;
                    }
                    _ => {}
                }
            }
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.session_id == session) {
                if let Some(facts) = backend.engine_tab_facts(&session) {
                    self.needs_redraw |= tab.closing != facts.closing;
                    tab.closing = facts.closing;
                }
                if !matches!(tab.execution_phase, ExecutionPhase::Running { .. }) {
                    self.remove_owner_view(session, "The viewed workflow has ended");
                }
            }
        }
    }

    fn install_owner_view(
        &mut self,
        index: usize,
        request: WorkflowOwnerView,
        result: Result<Arc<dyn InstanceBackend>, String>,
    ) {
        let source = self.tabs[index].session_id;
        let active = self.active_tab == index && self.active_dialog.is_none();
        let tab = &mut self.tabs[index];
        tab.viewer.take();
        let phase = tab.execution_phase.clone();
        tab.end_attach_session();
        tab.execution_phase = phase;
        let engine = result.and_then(|backend| {
            let engine = backend
                .claim_engine_tab(&request.tab_id)
                .ok_or_else(|| "the pinned workflow tab is no longer available".to_string())?;
            if !matches!(
                ExecutionPhase::of_session_state(engine.opened.session.state()),
                ExecutionPhase::Running { .. }
            ) {
                return Err("the pinned workflow has ended".into());
            }
            Ok((backend, engine))
        });
        let (backend, engine) = match engine {
            Ok(pair) => pair,
            Err(error) => {
                self.status_bar.notice = Some(format!("Unable to attach: {error}"));
                self.needs_redraw = true;
                return;
            }
        };
        let (mut view, startup) = Tab::from_engine(engine);
        view.host = TabHost::View;
        view.submittable = false;
        view.closable = true;
        view.close_refusal = None;
        view.execution_phase = ExecutionPhase::of_session_state(view.session.state());
        self.owner_views.views.insert(
            view.session_id,
            View {
                source,
                backend,
                read_only: request.read_only,
            },
        );
        self.tabs.push(view);
        let view_index = self.tabs.len() - 1;
        self.bind_startup(view_index, startup, Self::new_tab_pty_size());
        if active {
            self.active_tab = view_index;
            self.focus = Focus::ExecutionWindow;
        }
        self.needs_redraw = true;
    }

    pub(crate) fn detach_active_owner_view(&mut self) -> bool {
        let session = self.active_tab().session_id;
        if self.owner_views.source(session).is_none() {
            return false;
        }
        self.remove_owner_view(session, "Detached from workflow. It is still running.");
        true
    }

    pub(crate) fn close_owner_views_of(&mut self, source: SessionId) {
        for opening in self
            .owner_views
            .opening
            .iter()
            .filter(|opening| opening.source == source)
        {
            opening.cancel.cancel();
        }
        let sessions: Vec<_> = self
            .owner_views
            .views
            .iter()
            .filter_map(|(session, view)| (view.source == source).then_some(*session))
            .collect();
        for session in sessions {
            self.remove_owner_view(session, "Workflow view closed with its source tab");
        }
    }

    fn remove_owner_view(&mut self, session: SessionId, message: &str) {
        let Some(view) = self.owner_views.views.remove(&session) else {
            return;
        };
        // A secondary quit only stops the connection and releases subscriptions.
        view.backend.quit();
        self.pending_dialog_requests.remove(&session);
        if let Some(index) = self.tabs.iter().position(|tab| tab.session_id == session) {
            self.tabs.remove(index);
            if self.active_tab == index {
                self.active_dialog = None;
                self.command_dialog_active = false;
                self.command_dialog_deadline = None;
                self.focus = Focus::CommandBox;
                self.active_tab = self
                    .tabs
                    .iter()
                    .position(|tab| tab.session_id == view.source)
                    .unwrap_or_else(|| index.min(self.tabs.len().saturating_sub(1)));
            } else if self.active_tab > index {
                self.active_tab -= 1;
            }
            self.last_active_tab = self.active_tab;
        }
        self.status_bar.notice = Some(message.into());
        self.needs_redraw = true;
    }
}
