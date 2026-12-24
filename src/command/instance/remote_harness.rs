//! A production [`RemoteInstanceBackend`] reducer with no socket, for
//! presenter tests: frames go in through the same `handle_frame` / `resync`
//! the driver calls, and the frames the presenter sends come out. Private
//! state only; no daemon, network or host environment.
use super::*;
use crate::data::{
    annotations::Annotations,
    frontend_protocol::{FrontendKindWire, HelloEnv, FRONTEND_SUBPROTOCOL},
    instance_snapshot::{LabelColorWire, SessionView, SquadHealthWire, StatusLine, TabLabelWire},
    session::SessionType,
};

/// A secondary frontend of a resident instance that presents every engine
/// tab, as the TUI's Squad connection opens it.
pub(crate) struct EngineTabHarness {
    backend: Arc<RemoteInstanceBackend>,
    outbound: UnboundedReceiver<Outbound>,
}

impl EngineTabHarness {
    pub(crate) fn new(env: EnvSnapshot, cwd: &Path) -> Self {
        Self::with_view_mode(env, cwd, true)
    }

    pub(crate) fn standalone_view(env: EnvSnapshot, cwd: &Path) -> Self {
        Self::with_view_mode(env, cwd, false)
    }

    fn with_view_mode(env: EnvSnapshot, cwd: &Path, present_engine_tabs: bool) -> Self {
        let (outbound, outbound_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            instance_id: InstanceId::new(),
            pid: 42,
            role: FrontendRole::Secondary,
            address: cwd.join("no-daemon.sock"),
            catalogue: CommandCatalogue::get(),
            env,
            hello: hello_at(cwd),
            state: Mutex::new(State::default()),
            outbound,
            stop: CancellationToken::new(),
            next_ticket: AtomicU64::new(1),
            reconnects: AtomicU64::new(0),
            present_engine_tabs,
            runtime: tokio::runtime::Handle::current(),
        });
        Self {
            backend: Arc::new(RemoteInstanceBackend { shared }),
            outbound: outbound_rx,
        }
    }

    pub(crate) fn backend(&self) -> Arc<dyn InstanceBackend> {
        self.backend.clone()
    }

    /// The engine's welcome (or a reconnect's) snapshot.
    pub(crate) fn welcome(&self, snapshot: InstanceSnapshot) {
        let shared = &self.backend.shared;
        let mut state = shared.lock();
        resync(shared, &mut state, snapshot);
    }

    pub(crate) fn delta(&self, delta: InstanceDelta) {
        self.frame(EngineFrame::Delta(delta));
    }

    pub(crate) fn frame(&self, frame: EngineFrame) {
        let shared = &self.backend.shared;
        let mut state = shared.lock();
        handle_frame(shared, &mut state, 0, frame);
    }

    /// Frames the presenter side produced: queued ones and polled inputs.
    pub(crate) fn sent(&mut self) -> Vec<FrontendFrame> {
        let mut frames = Vec::new();
        while let Ok(item) = self.outbound.try_recv() {
            frames.push(item);
        }
        frames.extend(collect_inputs(&self.backend.shared));
        frames
            .into_iter()
            .map(|item| match item {
                Outbound::Frame(frame) => frame,
                Outbound::Ui { request, .. } => FrontendFrame::UiRequest(request),
            })
            .collect()
    }
}

fn hello_at(cwd: &Path) -> Hello {
    Hello {
        access: Default::default(),
        protocol: FRONTEND_SUBPROTOCOL.into(),
        build: "test-build".into(),
        kind: FrontendKindWire::Tui,
        role: FrontendRole::Secondary,
        annotations: Annotations::new(),
        cwd: cwd.to_path_buf(),
        argv: vec!["awman".into()],
        env: HelloEnv::from_pairs([("PATH", "/usr/bin:/bin".to_string())]),
        term_size: TermSize {
            cols: 100,
            rows: 30,
        },
        stdin_is_tty: true,
        stdout_is_tty: true,
        view: Some(crate::data::frontend_protocol::ViewScope::All),
        resume: None,
    }
}

/// An engine tab as the resident instance reports it.
pub(crate) fn engine_tab(cwd: &Path, tab_id: TabId, kind: TabKindWire, label: &str) -> TabSnapshot {
    TabSnapshot {
        open_request_id: None,
        tab_id,
        session: SessionView {
            session_id: SessionId::new(),
            session_type: SessionType::Local {
                workdir: cwd.to_path_buf(),
            },
            cwd: cwd.to_path_buf(),
            git_root: cwd.to_path_buf(),
            default_agent: None,
            labels: Default::default(),
        },
        kind,
        label: TabLabelWire {
            text: label.into(),
            color: LabelColorWire::Running,
        },
        execution_phase: ExecutionPhase::Running {
            command: format!("squad run {label}"),
        },
        current_workflow: None,
        current_container: None,
        workflow: None,
        workflow_invocation_id: None,
        context_path: None,
        worktree_path: None,
        slots: Vec::new(),
        focused_slot: None,
        yolo: None,
        yolo_mode: false,
        stuck: false,
        git_summary: None,
        status_log: vec![StatusLine {
            level: MessageLevel::Info,
            text: format!("{label}: step one finished"),
        }],
        agents_dashboard: None,
        last_container_summary: None,
        annotations: Annotations::new(),
        project_id: None,
        closable: true,
        submittable: false,
        close_refusal: None,
        closing: None,
    }
}

/// The resident instance's snapshot with `tabs` and its Squad tab set.
pub(crate) fn resident_snapshot(
    tabs: Vec<TabSnapshot>,
    squad: Option<crate::data::squad_tabs::SquadTabSetWire>,
) -> InstanceSnapshot {
    InstanceSnapshot {
        state_seq: 0,
        instance_id: InstanceId::new(),
        created_at: awman_time::Utc::now(),
        annotations: Annotations::new(),
        primary_frontend_kind: None,
        frontends: Vec::new(),
        tabs,
        active_tab_hint: None,
        squad_health: SquadHealthWire::Running,
        pending_dialogs: Vec::new(),
        running_jobs: 1,
        projects: Default::default(),
        squad,
    }
}
