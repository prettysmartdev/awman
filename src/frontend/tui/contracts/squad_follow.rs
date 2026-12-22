use super::*;
use crate::command::commands::squad::{
    gateway::TaskGateway,
    supervisor::{SquadStartError, SquadStartupResult},
};
use crate::command::error::CommandError;
use crate::command::instance::backend::*;
use crate::command::instance::{
    CloseTabOutcome, InitialTabOpened, InitialTabSpec, OpenTabRequest, OpenedTab, QuitPlan,
    SubmitRequest, SubmittedCommand,
};
use crate::command::stats_sampler::ContainerStatsSampler;
use crate::data::frontend_protocol::UiRequest;
use crate::data::ids::{InstanceId, TabId};
use crate::data::session::SessionId;
/// The production backend with an injectable engine loss (`health`).
struct LossBackend(Arc<dyn InstanceBackend>, Arc<std::sync::atomic::AtomicBool>);
impl InstanceBackend for LossBackend {
    fn kind(&self) -> BackendKind {
        self.0.kind()
    }
    fn instance_id(&self) -> InstanceId {
        self.0.instance_id()
    }
    fn catalogue(&self) -> &'static CommandCatalogue {
        self.0.catalogue()
    }
    fn open_initial(&self, spec: InitialTabSpec) -> InitialTabOpened {
        self.0.open_initial(spec)
    }
    fn open_tab(&self, request: OpenTabRequest) -> Result<OpenedTab, CommandError> {
        self.0.open_tab(request)
    }
    fn adopt_session(&self, session: &Session) {
        self.0.adopt_session(session)
    }
    fn session_snapshot(&self, session_id: &SessionId) -> Option<Session> {
        self.0.session_snapshot(session_id)
    }
    fn close_tab(&self, session_id: &SessionId) -> CloseTabOutcome {
        self.0.close_tab(session_id)
    }
    fn tab_id(&self, session_id: &SessionId) -> Option<TabId> {
        self.0.tab_id(session_id)
    }
    fn focus_hint(&self, session_id: &SessionId) {
        self.0.focus_hint(session_id)
    }
    fn resize_tab(&self, session_id: &SessionId, pty_size: (u16, u16)) {
        self.0.resize_tab(session_id, pty_size)
    }
    fn admit(&self, path: &[String]) -> Result<(), CommandError> {
        self.0.admit(path)
    }
    fn submit(&self, request: SubmitRequest) -> Result<SubmittedCommand, CommandError> {
        self.0.submit(request)
    }
    fn running_jobs(&self) -> usize {
        self.0.running_jobs()
    }
    fn stats_sampler(&self) -> ContainerStatsSampler {
        self.0.stats_sampler()
    }
    fn take_runtime_notices(&self) -> Vec<String> {
        self.0.take_runtime_notices()
    }
    fn ui_request(&self, request: UiRequest) -> UiTicket {
        self.0.ui_request(request)
    }
    fn poll(&self) -> Vec<BackendEvent> {
        self.0.poll()
    }
    fn quit(&self) -> QuitPlan {
        self.0.quit()
    }
    fn health(&self) -> Result<(), BackendLoss> {
        if self.1.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(BackendLoss::Transport("fixture daemon gone".into()));
        }
        self.0.health()
    }
    fn squad_admission(&self) -> Result<(), SquadStartError> {
        self.0.squad_admission()
    }
    fn squad_enabled_in_config(&self) -> Result<bool, CommandError> {
        self.0.squad_enabled_in_config()
    }
    fn squad_daemon_is_running(&self) -> Result<bool, CommandError> {
        self.0.squad_daemon_is_running()
    }
    fn start_squad_gateway(&self) -> std::sync::mpsc::Receiver<SquadStartupResult> {
        self.0.start_squad_gateway()
    }
    fn set_squad_gateway(&self, gateway: std::sync::Arc<dyn TaskGateway>) {
        self.0.set_squad_gateway(gateway)
    }
}

/// Window and dialog state of the tab when the detach key arrives.
#[derive(Debug, Clone, Copy)]
enum ViewerState {
    /// One agent-step slot, maximized, keys forwarded to its PTY.
    PtyFocus,
    /// Two parallel step slots, the second focused.
    ParallelSlot,
    /// The window minimized (e.g. after an ordinary Ctrl-M).
    Minimized,
    /// Between terminals: the leader slot was evicted, nothing shown yet.
    BetweenTerminals,
    /// A producer countdown is showing.
    Countdown,
    /// The Workflow Control Board is open.
    ControlBoard,
}

fn control_board() -> crate::data::dialog::DialogRequest {
    crate::data::dialog::DialogRequest::WorkflowControlBoard(
        serde_json::from_value(serde_json::json!({
            "title": "Workflow Control", "step_name": "build", "focused_step_name": "build",
            "failed": false,
            "choices": [
                {"choice": "finish_workflow", "label": "Finish workflow", "available": true},
                {"choice": "abort", "label": "Abort", "available": true}
            ],
            "can_dismiss": true, "dismiss_label": "Dismiss",
            "parallel_peer_count": 0, "parallel_peers_running": 0,
            "failure_lines": [], "in_parallel_group": false
        }))
        .unwrap(),
    )
}

/// WI 0180 detach regression: an ordinary tab hosting an attach viewer,
/// after leader → agent-step handoff (the tab is workflow-shaped), through
/// the real key handler. Every detach encoding ends only the viewer in every
/// window/dialog state: no byte reaches an agent, no abort/cancel or dialog
/// answer reaches the producer, and the tab can host a new viewer at once.
#[tokio::test]
async fn detach_after_handoff_ends_only_the_viewer_in_every_state() {
    use crate::data::dialog::DialogResponse;
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::detach_after_handoff_ends_only_the_viewer_in_every_state",
    ));
    let keys = [
        (KeyCode::Char('\\'), KeyModifiers::CONTROL),
        (KeyCode::Char('4'), KeyModifiers::CONTROL),
        (KeyCode::Char('c'), KeyModifiers::CONTROL),
        // Kitty-protocol Ctrl-Shift-C; with nothing to copy it detaches and
        // never becomes 0x03 on the agent's stdin.
        (
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
    ];
    let states = [
        ViewerState::PtyFocus,
        ViewerState::ParallelSlot,
        ViewerState::Minimized,
        ViewerState::BetweenTerminals,
        ViewerState::Countdown,
        ViewerState::ControlBoard,
    ];
    for (code, modifiers) in keys {
        for state in states {
            let mut app = app(&s);
            let cancel = app.active_tab().shared.command_cancel.clone();
            let (dialog_tx, dialog_rx) = std::sync::mpsc::channel();
            let (answer_tx, answer_rx) = std::sync::mpsc::channel::<DialogResponse>();
            let (engine_tx, mut engine_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut inputs = Vec::new();
            {
                let tab = app.active_tab_mut();
                tab.viewer = Some(crate::frontend::tui::viewer::ViewerSession::new(
                    "task_fixture",
                    cancel.clone(),
                ));
                tab.execution_phase = tabs::ExecutionPhase::Running {
                    command: "attach task_fixture".into(),
                };
                tab.dialog_request_rx = Some(dialog_rx);
                tab.dialog_response_tx = Some(answer_tx);
                tab.engine_tx = Some(engine_tx);
                // Handoff: the follower published workflow state.
                tab.shared
                    .workflow
                    .update_view(|view| *view = Some(Default::default()));
                let slots = match state {
                    ViewerState::BetweenTerminals => 0,
                    ViewerState::ParallelSlot => 2,
                    _ => 1,
                };
                for _ in 0..slots {
                    tab.start_container(
                        crate::data::launch_metadata::LaunchMetadata::unknown(
                            crate::data::launch_metadata::LaunchId::new(),
                        ),
                        "agent-step".into(),
                        80,
                        24,
                    );
                }
                for slot in tab.container_slots.iter_mut() {
                    let (input, received) = tokio::sync::mpsc::unbounded_channel();
                    slot.container_stdin_tx = Some(input);
                    inputs.push(received);
                }
                if matches!(state, ViewerState::ParallelSlot) {
                    tab.focused_slot_idx = 1;
                }
                tab.container_window_state = match state {
                    ViewerState::Minimized => tabs::ContainerWindowState::Minimized,
                    ViewerState::BetweenTerminals => tabs::ContainerWindowState::Hidden,
                    _ => tabs::ContainerWindowState::Maximized,
                };
            }
            app.focus = app::Focus::ExecutionWindow;
            match state {
                ViewerState::Countdown => {
                    app.active_dialog = Some(Dialog::WorkflowYoloCountdown(
                        crate::frontend::tui::dialogs::WorkflowYoloCountdownState {
                            step_name: "build".into(),
                            remaining_secs: 30,
                            kind: Default::default(),
                        },
                    ));
                }
                ViewerState::ControlBoard => {
                    dialog_tx.send(control_board()).unwrap();
                    app.poll_dialog_requests();
                    assert!(matches!(
                        app.active_dialog,
                        Some(Dialog::WorkflowControlBoard(_))
                    ));
                }
                _ => {}
            }
            let yolo_cancel = app.active_tab().shared.yolo_cancel_flag.clone();
            press(&mut app, code, modifiers);
            let case = format!("{code:?}+{modifiers:?} in {state:?}");
            assert!(cancel.is_cancelled(), "{case}: viewer not cancelled");
            assert!(app.active_tab().viewer.is_none(), "{case}");
            for received in &mut inputs {
                assert!(received.try_recv().is_err(), "{case}: byte reached agent");
            }
            assert!(
                !matches!(app.active_dialog, Some(Dialog::WorkflowCancelConfirm)),
                "{case}: abort confirmation opened"
            );
            assert!(
                app.active_dialog.is_none(),
                "{case}: viewer dialog left open"
            );
            assert!(
                answer_rx.try_recv().is_err(),
                "{case}: a dialog answer reached the producer"
            );
            assert!(
                engine_rx.try_recv().is_err(),
                "{case}: workflow control sent"
            );
            assert!(
                !yolo_cancel.load(std::sync::atomic::Ordering::Relaxed),
                "{case}: producer countdown dismissed"
            );
            // Viewer resources are released and the view is restored.
            let tab = app.active_tab();
            assert!(tab.container_slots.is_empty(), "{case}");
            assert!(tab.command_result_rx.is_none(), "{case}");
            assert!(tab.dialog_response_tx.is_none(), "{case}");
            assert!(tab.engine_tx.is_none(), "{case}");
            assert!(tab.shared.workflow.snapshot().view.is_none(), "{case}");
            assert!(
                matches!(tab.execution_phase, tabs::ExecutionPhase::Idle),
                "{case}"
            );
            // Immediate reattach: a fresh, live token for the next viewer.
            assert!(!tab.shared.command_cancel.is_cancelled(), "{case}");
            drop(app);
        }
    }
    s.finish();
}

/// Without a viewer the same tab keeps the workflow meanings: Ctrl-C asks to
/// abort the running workflow (a separate, labelled action), and the WCB's
/// Abort stays available.
#[tokio::test]
async fn without_a_viewer_ctrl_c_still_offers_the_explicit_abort() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::without_a_viewer_ctrl_c_still_offers_the_explicit_abort",
    ));
    let mut app = app(&s);
    let cancel = app.active_tab().shared.command_cancel.clone();
    app.active_tab_mut().execution_phase = tabs::ExecutionPhase::Running {
        command: "exec workflow fixture".into(),
    };
    app.active_tab()
        .shared
        .workflow
        .update_view(|view| *view = Some(Default::default()));
    app.focus = app::Focus::CommandBox;
    press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        app.active_dialog,
        Some(Dialog::WorkflowCancelConfirm)
    ));
    assert!(!cancel.is_cancelled());
    // No producer dialog is pending: this confirmation is a local, explicit
    // workflow cancellation and must reach the owner through the token.
    let (answer, responses) = std::sync::mpsc::channel();
    app.active_tab_mut().dialog_response_tx = Some(answer);
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(cancel.is_cancelled());
    assert!(responses.try_recv().is_err());
    assert!(app.active_dialog.is_none());
    drop(app);
    s.finish();
}

#[tokio::test]
async fn restored_remote_attach_can_detach_between_terminals() {
    use crate::command::instance::remote::harness::{
        engine_tab, resident_snapshot, EngineTabHarness,
    };
    use crate::data::frontend_protocol::{FrontendFrame, TabKindWire};
    use crate::data::instance_snapshot::ExecutionPhase;
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::restored_remote_attach_can_detach_between_terminals",
    ));
    let local = app(&s);
    let env = local.active_tab().session.env().clone();
    drop(local);
    let mut engine = EngineTabHarness::new(env, &s.work());
    let id = TabId::new();
    let mut snapshot = engine_tab(&s.work(), id.clone(), TabKindWire::Normal, "viewer");
    snapshot.execution_phase = ExecutionPhase::Running {
        command: "attach".into(),
    };
    snapshot.workflow = Some(Default::default());
    engine.welcome(resident_snapshot(vec![snapshot], None));
    let backend = engine.backend();
    let opened = backend.claim_engine_tab(&id).unwrap().opened;
    let (tab, startup) = Tab::from_opened(opened);
    let mut view = App::with_backend(backend, tab, tokio::runtime::Handle::current());
    view.bind_startup(0, startup, (80, 24));
    view.tick_all_tabs();
    assert!(view.active_tab().viewer.is_some());
    assert!(view.active_tab().container_slots.is_empty());
    press(&mut view, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(view.active_tab().viewer.is_none());
    assert!(view.active_dialog.is_none());
    let frames = engine.sent();
    assert!(frames.iter().any(|frame| matches!(frame,
        FrontendFrame::Cancel { tab_id, .. } if *tab_id == id
    )));
    assert!(!frames.iter().any(|frame| matches!(
        frame,
        FrontendFrame::DialogResponse { .. } | FrontendFrame::WorkflowRequest { .. }
    )));
    drop(view);
    drop(engine);
    s.finish();
}

#[tokio::test]
async fn standalone_secondary_view_detaches_without_cancelling_the_owner() {
    use crate::command::instance::remote::harness::{
        engine_tab, resident_snapshot, EngineTabHarness,
    };
    use crate::data::frontend_protocol::{FrontendFrame, TabKindWire};
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::standalone_secondary_view_detaches_without_cancelling_the_owner",
    ));
    let local = app(&s);
    let env = local.active_tab().session.env().clone();
    drop(local);
    for key in [KeyCode::Char('c'), KeyCode::Char('\\')] {
        let mut engine = EngineTabHarness::standalone_view(env.clone(), &s.work());
        let id = TabId::new();
        let mut snapshot = engine_tab(&s.work(), id.clone(), TabKindWire::Normal, "workflow");
        snapshot.execution_phase = tabs::ExecutionPhase::Running {
            command: "exec workflow".into(),
        };
        snapshot.workflow = Some(Default::default());
        engine.welcome(resident_snapshot(vec![snapshot], None));
        let backend = engine.backend();
        let (tab, startup) = Tab::from_opened(backend.claim_engine_tab(&id).unwrap().opened);
        let mut view = App::with_backend(backend.clone(), tab, tokio::runtime::Handle::current());
        view.bind_startup(0, startup, (80, 24));
        view.tick_all_tabs();
        let cancel = view.active_tab().shared.command_cancel.clone();
        view.active_dialog = Some(Dialog::WorkflowCancelConfirm);
        press(&mut view, key, KeyModifiers::CONTROL);
        assert!(view.should_quit);
        assert!(!cancel.is_cancelled());
        assert!(!backend.quit().cancel_running);
        drop(view);
        assert!(!cancel.is_cancelled());
        assert!(engine.sent().iter().all(|frame| !matches!(
            frame,
            FrontendFrame::Quit
                | FrontendFrame::Cancel { .. }
                | FrontendFrame::CloseTab { .. }
                | FrontendFrame::DialogResponse { .. }
        )));
    }
    s.finish();
}

#[tokio::test]
async fn scoped_owner_attach_detaches_to_its_source_in_every_window_state() {
    use crate::command::instance::remote::harness::{
        engine_tab, resident_snapshot, EngineTabHarness,
    };
    use crate::data::frontend_protocol::{FrontendFrame, TabKindWire};
    use crate::data::terminal::WorkflowOwnerView;
    use crate::frontend::tui::owner_views::OwnerViewConnector;
    use std::time::Duration;

    struct Connector(Arc<dyn InstanceBackend>);
    #[async_trait::async_trait]
    impl OwnerViewConnector for Connector {
        async fn connect(
            &self,
            _: &WorkflowOwnerView,
            _: &Session,
        ) -> Result<Arc<dyn InstanceBackend>, String> {
            Ok(self.0.clone())
        }
    }
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::scoped_owner_attach_detaches_to_its_source_in_every_window_state",
    ));
    let mut app = app(&s);
    let source = app.active_tab().session_id;
    let env = app.active_tab().session.env().clone();
    for key in [KeyCode::Char('c'), KeyCode::Char('\\')] {
        for state in [
            ViewerState::PtyFocus,
            ViewerState::ParallelSlot,
            ViewerState::Minimized,
            ViewerState::BetweenTerminals,
            ViewerState::Countdown,
            ViewerState::ControlBoard,
        ] {
            let mut engine = EngineTabHarness::new(env.clone(), &s.work());
            let id = TabId::new();
            let mut snapshot = engine_tab(&s.work(), id.clone(), TabKindWire::Normal, "workflow");
            snapshot.execution_phase = tabs::ExecutionPhase::Running {
                command: "exec workflow".into(),
            };
            snapshot.workflow = Some(Default::default());
            engine.welcome(resident_snapshot(vec![snapshot], None));
            let backend = engine.backend();
            app.owner_views
                .set_connector(Arc::new(Connector(backend.clone())));
            app.begin_owner_view(
                app.active_tab,
                WorkflowOwnerView {
                    instance_id: backend.instance_id(),
                    tab_id: id,
                    label: "workflow".into(),
                    read_only: false,
                    annotations: Default::default(),
                },
            );
            awman_test_support::wait_for_async("owner view", Duration::from_secs(5), || {
                app.tick_all_tabs();
                std::future::ready(app.active_owner_view().then_some(()))
            })
            .await;
            let (input, mut received) = tokio::sync::mpsc::unbounded_channel();
            let mut parallel_input = None;
            if !matches!(state, ViewerState::BetweenTerminals) {
                let tab = app.active_tab_mut();
                tab.start_container(
                    crate::data::launch_metadata::LaunchMetadata::unknown(
                        crate::data::launch_metadata::LaunchId::new(),
                    ),
                    "build".into(),
                    80,
                    24,
                );
                tab.focused_slot_mut().unwrap().container_stdin_tx = Some(input);
                tab.container_window_state = if matches!(state, ViewerState::Minimized) {
                    tabs::ContainerWindowState::Minimized
                } else {
                    tabs::ContainerWindowState::Maximized
                };
                if matches!(state, ViewerState::ParallelSlot) {
                    let mut slot = tabs::ContainerSlot::new(
                        "test".into(),
                        crate::data::launch_metadata::LaunchMetadata::unknown(
                            crate::data::launch_metadata::LaunchId::new(),
                        ),
                        1,
                    );
                    let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
                    parallel_input = Some(receiver);
                    slot.container_stdin_tx = Some(input);
                    tab.container_slots.push(slot);
                    tab.focused_slot_idx = 1;
                }
            }
            if matches!(state, ViewerState::Countdown) {
                app.active_dialog = Some(Dialog::WorkflowYoloCountdown(
                    crate::frontend::tui::dialogs::WorkflowYoloCountdownState {
                        step_name: "build".into(),
                        remaining_secs: 30,
                        kind: Default::default(),
                    },
                ));
            } else if matches!(state, ViewerState::ControlBoard) {
                // Use the same conversion as the ordinary dialog path.
                app.pending_dialog_requests
                    .insert(app.active_tab().session_id, control_board());
                app.poll_dialog_requests();
                assert!(matches!(
                    app.active_dialog,
                    Some(Dialog::WorkflowControlBoard(_))
                ));
                let screen = draw(&mut app, 160, 40);
                assert!(screen.contains("[a] Abort"), "{screen}");
                assert!(screen.contains("Detach viewer"), "{screen}");
                assert!(!screen.contains("[^C] Abort"), "{screen}");
            }
            app.focus = app::Focus::ExecutionWindow;
            let cancel = app.active_tab().shared.command_cancel.clone();
            press(&mut app, key, KeyModifiers::CONTROL);
            assert_eq!(app.active_tab().session_id, source);
            assert!(!app.should_quit);
            assert!(app.active_dialog.is_none());
            assert!(!cancel.is_cancelled());
            assert!(received.try_recv().is_err());
            if let Some(mut received) = parallel_input {
                assert!(received.try_recv().is_err());
            }
            assert!(engine.sent().iter().all(|frame| !matches!(
                frame,
                FrontendFrame::Quit
                    | FrontendFrame::Cancel { .. }
                    | FrontendFrame::CloseTab { .. }
                    | FrontendFrame::DialogResponse { .. }
                    | FrontendFrame::CancelCountdown { .. }
                    | FrontendFrame::WorkflowRequest { .. }
            )));
        }
    }
    // The explicit board abort is a producer dialog response, distinct
    // from either viewer-detach shortcut.
    let mut engine = EngineTabHarness::new(env.clone(), &s.work());
    let id = TabId::new();
    engine.welcome(resident_snapshot(
        vec![engine_tab(
            &s.work(),
            id.clone(),
            TabKindWire::Normal,
            "workflow",
        )],
        None,
    ));
    let backend = engine.backend();
    app.owner_views
        .set_connector(Arc::new(Connector(backend.clone())));
    app.begin_owner_view(
        app.active_tab,
        WorkflowOwnerView {
            instance_id: backend.instance_id(),
            tab_id: id.clone(),
            label: "workflow".into(),
            read_only: false,
            annotations: Default::default(),
        },
    );
    awman_test_support::wait_for_async("owner control view", Duration::from_secs(5), || {
        app.tick_all_tabs();
        std::future::ready(app.active_owner_view().then_some(()))
    })
    .await;
    app.active_tab()
        .shared
        .workflow
        .set_context_path(Some(s.work().join("context")));
    assert!(!crate::frontend::tui::viewer::intercept_viewer_detach(
        &mut app,
        KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )
    ));
    assert!(app.active_owner_view());
    let dialog_id = crate::data::ids::DialogId::new();
    engine.frame(crate::data::frontend_protocol::EngineFrame::DialogRequest {
        dialog_id: dialog_id.clone(),
        tab_id: id,
        request: control_board(),
    });
    app.tick_all_tabs();
    app.poll_dialog_requests();
    assert!(matches!(
        app.active_dialog,
        Some(Dialog::WorkflowControlBoard(_))
    ));
    press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
    assert!(engine.sent().iter().any(|frame| matches!(
        frame, FrontendFrame::DialogResponse {
            dialog_id: actual,
            response: crate::data::dialog::DialogResponse::Workflow(crate::data::dialog::WorkflowChoice::Abort),
        } if actual == &dialog_id
    )));
    app.close_active_tab();
    assert_eq!(app.active_tab().session_id, source);

    // A source tab that closes while its viewer is in the background must
    // drop that connection and never display the orphan in Default.
    let spare = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let spare_id = spare.id();
    app.push_tab(Tab::new(spare));
    let mut engine = EngineTabHarness::new(env, &s.work());
    let id = TabId::new();
    engine.welcome(resident_snapshot(
        vec![engine_tab(
            &s.work(),
            id.clone(),
            TabKindWire::Normal,
            "workflow",
        )],
        None,
    ));
    let backend = engine.backend();
    app.owner_views
        .set_connector(Arc::new(Connector(backend.clone())));
    app.begin_owner_view(
        app.active_tab,
        WorkflowOwnerView {
            instance_id: backend.instance_id(),
            tab_id: id,
            label: "workflow".into(),
            read_only: true,
            annotations: Default::default(),
        },
    );
    awman_test_support::wait_for_async("background owner view", Duration::from_secs(5), || {
        app.tick_all_tabs();
        std::future::ready(app.active_owner_view().then_some(()))
    })
    .await;
    let attached = app.active_tab().session_id;
    assert!(!app.remote_view.reports_session(attached));
    app.pending_dialog_requests
        .insert(attached, control_board());
    app.poll_dialog_requests();
    for (key, mods) in [
        (KeyCode::Char('a'), KeyModifiers::NONE),
        (KeyCode::Enter, KeyModifiers::NONE),
        (KeyCode::Esc, KeyModifiers::NONE),
        (KeyCode::Char('w'), KeyModifiers::CONTROL),
    ] {
        press(&mut app, key, mods);
        assert!(matches!(
            app.active_dialog,
            Some(Dialog::WorkflowControlBoard(_))
        ));
        assert!(app
            .status_bar
            .notice
            .as_ref()
            .is_some_and(|notice| notice.contains("read-only")));
    }
    let screen = draw(&mut app, 160, 40);
    assert!(screen.contains("Read-only view"), "{screen}");
    assert!(!screen.contains("[^C] Abort"), "{screen}");
    assert!(engine.sent().iter().all(|frame| !matches!(
        frame,
        FrontendFrame::DialogResponse { .. }
            | FrontendFrame::CancelCountdown { .. }
            | FrontendFrame::WorkflowRequest { .. }
    )));
    app.active_tab = app
        .tabs
        .iter()
        .position(|tab| tab.session_id == source)
        .unwrap();
    app.close_active_tab();
    assert!(!app.should_quit);
    assert_eq!(app.active_tab().session_id, spare_id);
    assert_eq!(app.visible_tab_indices().len(), 1);
    assert!(engine.sent().iter().all(|frame| !matches!(
        frame,
        FrontendFrame::Quit | FrontendFrame::CloseTab { .. } | FrontendFrame::Cancel { .. }
    )));
    drop(app);
    s.finish();
}

#[tokio::test]
async fn ordinary_remote_tab_close_retires_its_view_and_confirmation() {
    use crate::command::instance::remote::harness::{
        engine_tab, resident_snapshot, EngineTabHarness,
    };
    use crate::data::frontend_protocol::{FrontendFrame, TabKindWire};
    use crate::data::instance_snapshot::InstanceDelta;
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::ordinary_remote_tab_close_retires_its_view_and_confirmation",
    ));
    let local = app(&s);
    let env = local.active_tab().session.env().clone();
    drop(local);
    let mut engine = EngineTabHarness::new(env, &s.work());
    let first = TabId::new();
    let second = TabId::new();
    engine.welcome(resident_snapshot(
        vec![
            engine_tab(&s.work(), first.clone(), TabKindWire::Normal, "first"),
            engine_tab(&s.work(), second.clone(), TabKindWire::Normal, "second"),
        ],
        None,
    ));
    let backend = engine.backend();
    let (one, startup) = Tab::from_opened(backend.claim_engine_tab(&first).unwrap().opened);
    let previous = one.session_id;
    let mut app = App::with_backend(backend.clone(), one, tokio::runtime::Handle::current());
    app.bind_startup(0, startup, (80, 24));
    let (two, startup) = Tab::from_opened(backend.claim_engine_tab(&second).unwrap().opened);
    let removed = two.session_id;
    app.tabs.push(two);
    app.bind_startup(1, startup, (80, 24));
    app.active_tab = 1;
    app.active_dialog = Some(Dialog::WorkflowCancelConfirm);
    engine.delta(InstanceDelta::TabClosed { tab_id: second });
    assert!(backend.tab_id(&removed).is_none());
    app.tick_all_tabs();
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active_tab().session_id, previous);
    assert!(app.active_dialog.is_none());
    assert!(!app.should_quit);
    assert!(!engine.sent().iter().any(|frame| matches!(
        frame,
        FrontendFrame::CloseTab { .. } | FrontendFrame::Cancel { .. }
    )));
    drop(app);
    s.finish();
}

#[tokio::test]
async fn ordinary_detach_still_minimizes_its_running_container() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_follow::ordinary_detach_still_minimizes_its_running_container",
    ));
    let mut app = app(&s);
    app.active_tab_mut().start_container(
        crate::data::launch_metadata::LaunchMetadata::unknown(
            crate::data::launch_metadata::LaunchId::new(),
        ),
        "owned".into(),
        80,
        24,
    );
    app.active_tab_mut().container_window_state = tabs::ContainerWindowState::Maximized;
    app.active_tab_mut().execution_phase = tabs::ExecutionPhase::Running {
        command: "exec prompt fixture".into(),
    };
    let cancel = app.active_tab().shared.command_cancel.clone();
    let (input, mut received) = tokio::sync::mpsc::unbounded_channel();
    app.active_tab_mut()
        .focused_slot_mut()
        .unwrap()
        .container_stdin_tx = Some(input);
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    assert_eq!(
        app.active_tab().container_window_state,
        tabs::ContainerWindowState::Minimized
    );
    assert!(app.status_bar.text.contains("ctrl-m to return"));
    assert!(!cancel.is_cancelled());
    assert!(received.try_recv().is_err());
    drop(app);
    s.finish();
}

#[cfg(unix)]
mod daemon_journey;
