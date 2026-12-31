//! Real attach dispatch in an ordinary tab -> Dispatch -> AttachCommand -> terminal sessions
//! and WebSocket client -> production TUI bridge/emulator. Only the task
//! gateway and the terminal producer are doubles; no host agent is invoked.
use super::*;
use crate::command::commands::attach::resolve::{read_pinned_terminals, RunResolver};
use crate::command::commands::squad::gateway::{CreateTask, DaemonStatus, UpdateTask};
use crate::command::commands::squad::run_resolver::TaskRunResolver;
use crate::command::terminals::{AccessPolicy, OwnerEventLog, OwnerResolver, TerminalOperations};
use crate::data::daemon_state::FeatureName;
use crate::data::execution_event::{EventPayload, EventSource, EventSourcePhase};
use crate::data::fs::{Run, RunStatus, Task, TaskStatus};
use crate::data::ids::{RunId, TaskId, TerminalId};
use crate::data::terminal::{
    TerminalClientFrame, TerminalFrame, TerminalOwner, TerminalOwnerInfo, ViewerIdentity,
    TERMINAL_SUBPROTOCOL,
};
use crate::data::workflow_state::{PhaseStepState, PhaseStepStatus, WorkflowPhase, WorkflowState};
use crate::engine::remote::terminal_client::{TerminalClientOptions, TerminalStream};
use crate::engine::terminal_hub::{
    input_channel, SubscribeOptions, TerminalHandle, TerminalHub, TerminalInput,
    TerminalRegistration,
};
use async_trait::async_trait;
use axum::extract::{
    ws::{Message, WebSocketUpgrade},
    Path, Query, State,
};
use axum::response::Response;
use futures_util::SinkExt;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct Events;
impl OwnerEventLog for Events {
    fn append(&self, _: &TerminalOwner, _: EventPayload) {}
}
impl OwnerResolver for Events {
    fn active_run(&self, _: &TaskId) -> Option<RunId> {
        None
    }
}

struct Daemon {
    hub: Arc<TerminalHub>,
    ops: Arc<TerminalOperations>,
    clients: AtomicUsize,
    frames: Mutex<Vec<(TerminalId, TerminalClientFrame)>>,
    expected_stale_resize: Mutex<Option<TerminalId>>,
    streams: Mutex<CancellationToken>,
}

async fn terminal(
    State(daemon): State<Arc<Daemon>>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let id = TerminalId::parse(&id).unwrap();
    let mut viewer = ViewerIdentity::local();
    viewer.read_only = query.get("read_only").is_some_and(|v| v == "true");
    let mut session = daemon
        .ops
        .open_with(
            &id,
            viewer,
            SubscribeOptions {
                history: query.get("history").is_some_and(|v| v == "true"),
            },
        )
        .unwrap();
    let stop = daemon.streams.lock().unwrap().clone();
    ws.protocols([TERMINAL_SUBPROTOCOL]).on_upgrade(move |mut socket| async move {
        daemon.clients.fetch_add(1, Ordering::SeqCst);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                incoming = socket.recv() => {
                    let Some(Ok(Message::Text(text))) = incoming else { break; };
                    let frame: TerminalClientFrame = serde_json::from_str(&text).unwrap();
                    let resize = matches!(frame, TerminalClientFrame::Resize { .. });
                    daemon.frames.lock().unwrap().push((id.clone(), frame.clone()));
                    match session.handle_client_frame(frame) {
                        Ok(response) => {
                            for frame in response.frames {
                                if socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())).await.is_err() { break; }
                            }
                            if response.detached { break; }
                        }
                        // This regression deliberately fences one in-flight resize.
                        // Every other refusal on an open terminal still fails the fixture.
                        Err(crate::command::terminals::TerminalRefusal::InputNotAllowed)
                            if resize && {
                                let mut expected = daemon.expected_stale_resize.lock().unwrap();
                                if expected.as_ref() == Some(&id) { expected.take(); true } else { false }
                            } => {
                            let error = crate::frontend::api::terminals::refusal_error(
                                &crate::command::terminals::TerminalRefusal::InputNotAllowed,
                            );
                            let frame = TerminalFrame::Error { code: error.code.to_owned(), error: error.message };
                            if socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())).await.is_err() { break; }
                        }
                        // As in production, a frame that crosses the terminal's exit is
                        // answered and the viewer still gets its `Exit`. While the
                        // terminal is open, a correct client is never refused.
                        Err(refusal) if daemon.hub.get(&id).is_ok_and(|t| t.state != crate::data::terminal::TerminalState::Open) => {
                            let error = crate::frontend::api::terminals::refusal_error(&refusal);
                            let frame = TerminalFrame::Error { code: error.code.to_owned(), error: error.message };
                            if socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())).await.is_err() { break; }
                        }
                        Err(_) => panic!("the client sent a frame refused by terminal policy"),
                    }
                }
                frame = session.next_frame() => {
                    let Some(frame) = frame else { break; };
                    let exited = matches!(frame, TerminalFrame::Exit { .. });
                    if socket.send(Message::Text(serde_json::to_string(&frame).unwrap().into())).await.is_err() || exited { break; }
                }
            }
        }
        session.detach(crate::data::terminal::DetachReason::User);
        let _ = socket.close().await;
        daemon.clients.fetch_sub(1, Ordering::SeqCst);
    })
}

struct GatewayState {
    run: Run,
    workflow: Option<WorkflowState>,
    failed: bool,
    replace_during_terminals: bool,
    replace_during_workflow: bool,
    opens: Vec<(TerminalId, TerminalClientOptions)>,
}
struct Gateway {
    task: Task,
    state: Mutex<GatewayState>,
    hub: Arc<TerminalHub>,
    endpoint: PathBuf,
}
impl Gateway {
    fn check(&self) -> Result<(), CommandError> {
        if self.state.lock().unwrap().failed {
            Err(CommandError::DaemonNotRunning)
        } else {
            Ok(())
        }
    }
    fn run_id(&self) -> RunId {
        self.state.lock().unwrap().run.id.clone()
    }
    fn register(
        &self,
        step: Option<&str>,
    ) -> (TerminalHandle, tokio::sync::mpsc::Receiver<Vec<u8>>) {
        self.register_as(step, "fixture", None)
    }
    /// A terminal recorded with its own agent and runtime: what the viewer
    /// must show for it, whatever it runs on itself.
    fn register_as(
        &self,
        step: Option<&str>,
        agent: &str,
        runtime: Option<crate::data::config::runtime::RuntimeKind>,
    ) -> (TerminalHandle, tokio::sync::mpsc::Receiver<Vec<u8>>) {
        let (stdin, rx) = input_channel();
        let mut source = EventSource::phase(if step.is_none() {
            EventSourcePhase::Leader
        } else {
            EventSourcePhase::Main
        });
        source.step_name = step.map(str::to_owned);
        source.container = Some(step.unwrap_or("leader").into());
        let handle = self.hub.register(
            TerminalRegistration {
                runtime,
                automation: None,
                owner: TerminalOwnerInfo {
                    owner: TerminalOwner::Run(self.run_id()),
                    feature: FeatureName::Squad,
                    source: Some(source),
                    attempt: 1,
                    allow_remote_input: false,
                },
                agent: agent.into(),
                model: None,
                cols: 80,
                rows: 6,
            },
            TerminalInput {
                stdin,
                resize: None,
            },
        );
        (handle, rx)
    }
}
#[async_trait]
impl TaskGateway for Gateway {
    async fn get(&self, _: &str) -> Result<Task, CommandError> {
        self.check()?;
        Ok(self.task.clone())
    }
    async fn list(&self) -> Result<Vec<Task>, CommandError> {
        self.check()?;
        Ok(vec![self.task.clone()])
    }
    async fn runs(&self, _: &str, _: usize) -> Result<Vec<Run>, CommandError> {
        self.check()?;
        Ok(vec![self.state.lock().unwrap().run.clone()])
    }
    async fn workflow_state(&self, _: &str) -> Result<Option<WorkflowState>, CommandError> {
        self.check()?;
        let mut state = self.state.lock().unwrap();
        let workflow = state.workflow.clone();
        if state.replace_during_workflow {
            state.run.id = RunId::new();
        }
        Ok(workflow)
    }
    async fn run_terminals(
        &self,
        run: &RunId,
    ) -> Result<Vec<crate::data::terminal::TerminalRecord>, CommandError> {
        self.check()?;
        let records = self.hub.list(Some(&TerminalOwner::Run(run.clone())));
        let mut state = self.state.lock().unwrap();
        if state.replace_during_terminals {
            state.run.id = RunId::new();
        }
        Ok(records)
    }
    async fn open_terminal(
        &self,
        id: &TerminalId,
        options: &TerminalClientOptions,
        _: &EnvSnapshot,
    ) -> Result<TerminalStream, CommandError> {
        self.check()?;
        self.state
            .lock()
            .unwrap()
            .opens
            .push((id.clone(), options.clone()));
        Ok(TerminalStream::connect_local(&self.endpoint, id, options).await?)
    }
    async fn create(&self, _: CreateTask) -> Result<Task, CommandError> {
        unreachable!()
    }
    async fn update(&self, _: &str, _: UpdateTask) -> Result<Task, CommandError> {
        unreachable!()
    }
    async fn set_status(&self, _: &str, _: TaskStatus) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn trigger(&self, _: &str) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn cancel(&self, _: &str) -> Result<(), CommandError> {
        panic!("detach must never cancel the daemon run")
    }
    async fn delete(&self, _: &str) -> Result<(), CommandError> {
        unreachable!()
    }
    async fn status(&self) -> Result<DaemonStatus, CommandError> {
        unreachable!()
    }
}

struct Fixture {
    sandbox: TestSandbox,
    gateway: Arc<Gateway>,
    daemon: Arc<Daemon>,
    stop: CancellationToken,
    server: tokio::task::JoinHandle<()>,
}
impl Fixture {
    async fn new(test: &'static str) -> Self {
        Self::with_hub(test, Default::default()).await
    }
    /// hygiene-allow(H4): the production TerminalStream client requires a private Unix socket. It is below sandbox.sock_dir(); finish cancels and joins its server, waits for all owned viewers and removes the socket directory.
    async fn with_hub(
        test: &'static str,
        hub_config: crate::engine::terminal_hub::TerminalHubConfig,
    ) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let sandbox = TestSandbox::for_test(TestCase::component(test));
        let task: Task = serde_json::from_value(serde_json::json!({
            "id": TaskId::new(), "name": "selected-task", "description": "fixture",
            "repo_scope": sandbox.work(), "mount_scope": "directory", "overlays": [],
            "interval_secs": 60, "status": "active", "created_at": awman_time::Utc::now(), "updated_at": awman_time::Utc::now()
        })).unwrap();
        let run: Run = serde_json::from_value(serde_json::json!({
            "id": RunId::new(), "task_id": task.id, "status": "running", "started_at": awman_time::Utc::now()
        })).unwrap();
        let dir = sandbox.sock_dir().join("f");
        crate::data::fs::private_files::create_private_dir(&dir).unwrap();
        let endpoint = dir.join("terminal.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
        let hub = Arc::new(TerminalHub::new(hub_config));
        let ops = Arc::new(TerminalOperations::new(
            hub.clone(),
            Arc::new(AccessPolicy::default),
            Arc::new(Events),
            Arc::new(Events),
        ));
        let daemon = Arc::new(Daemon {
            hub: hub.clone(),
            ops,
            clients: AtomicUsize::new(0),
            frames: Mutex::new(vec![]),
            expected_stale_resize: Mutex::new(None),
            streams: Mutex::new(CancellationToken::new()),
        });
        let router = axum::Router::new()
            .route("/v1/terminals/{id}", axum::routing::get(terminal))
            .with_state(daemon.clone());
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(stopped.cancelled_owned())
                .await
                .unwrap();
        });
        let gateway = Arc::new(Gateway {
            task,
            state: Mutex::new(GatewayState {
                run,
                workflow: None,
                failed: false,
                replace_during_terminals: false,
                replace_during_workflow: false,
                opens: vec![],
            }),
            hub,
            endpoint,
        });
        Self {
            sandbox,
            gateway,
            daemon,
            stop,
            server,
        }
    }
    /// An ordinary tab: the viewer is a tab-hosted attach, not a Squad tab.
    fn app(&self) -> App {
        let app = super::app(&self.sandbox);
        app.backend.set_squad_gateway(self.gateway.clone());
        app
    }
    async fn finish(self) {
        self.daemon.streams.lock().unwrap().cancel();
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.server)
            .await
            .unwrap()
            .unwrap();
        awman_test_support::wait_for(
            "owned terminal viewers to close",
            Duration::from_secs(5),
            || (self.daemon.clients.load(Ordering::SeqCst) == 0).then_some(()),
        );
        std::fs::remove_file(&self.gateway.endpoint).unwrap();
        std::fs::remove_dir(self.gateway.endpoint.parent().unwrap()).unwrap();
        self.sandbox.finish();
    }
}

/// The task alias of generic attach, through the production Dispatch path.
fn attach(app: &mut App) {
    app.spawn_command(
        Dispatch::<TuiCommandFrontend>::parse_command_box_input("squad attach selected-task")
            .unwrap(),
    );
}
fn viewing(app: &App) -> bool {
    app.active_tab().viewer.is_some()
}
fn wait(app: &mut App, label: &str, predicate: impl Fn(&App) -> bool) {
    awman_test_support::wait_for(label, Duration::from_secs(8), || {
        app.tick_all_tabs();
        predicate(app).then_some(())
    });
}
fn status(app: &App) -> String {
    app.active_tab()
        .shared
        .attach_status
        .lock()
        .unwrap()
        .as_ref()
        .map(|m| m.text.clone())
        .unwrap_or_default()
}
fn workflow(phase: WorkflowPhase) -> WorkflowState {
    let steps: Vec<crate::data::workflow_definition::WorkflowStep> =
        serde_json::from_value(serde_json::json!([
            {"name":"build","agent":"fixture","prompt_template":"fixture"},
            {"name":"review","agent":"fixture","prompt_template":"fixture","depends_on":[]}
        ]))
        .unwrap();
    let mut state = WorkflowState::new("pinned-workflow".into(), &steps, "fixture".into(), None);
    state.current_phase = phase;
    state.setup_step_states.push(PhaseStepState {
        description: "prepare workspace".into(),
        status: PhaseStepStatus::Running,
    });
    state.teardown_step_states.push(PhaseStepState {
        description: "publish result".into(),
        status: PhaseStepStatus::Pending,
    });
    state
}

// A new owner can take the terminal while a previous viewer's resize is in
// flight. Policy must refuse those stale bytes, without killing that viewer's
// output subscription or stranding the fixture's owned socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_viewer_resize_is_refused_and_output_and_cleanup_continue() {
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::stale_viewer_resize_is_refused_and_output_and_cleanup_continue").await;
    let (producer, mut input) = f.gateway.register(None);
    let mut stream = TerminalStream::connect_local(
        &f.gateway.endpoint,
        producer.id(),
        &TerminalClientOptions::default(),
    )
    .await
    .unwrap();
    stream.send(TerminalClientFrame::TakeControl).await.unwrap();
    awman_test_support::wait_for("first viewer holds control", Duration::from_secs(5), || {
        f.daemon.ops.control_holder(producer.id())
    });
    let mut replacement = f
        .daemon
        .ops
        .open_with(
            producer.id(),
            ViewerIdentity::local(),
            SubscribeOptions::default(),
        )
        .unwrap();
    replacement
        .handle_client_frame(TerminalClientFrame::TakeControl)
        .unwrap();
    *f.daemon.expected_stale_resize.lock().unwrap() = Some(producer.id().clone());
    stream
        .send(TerminalClientFrame::Resize {
            cols: 101,
            rows: 31,
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let TerminalFrame::Error { code, .. } = stream
                .next()
                .await
                .unwrap()
                .expect("a refusal keeps the viewer connected")
            {
                assert_eq!(code, "input_not_allowed");
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(f.daemon.expected_stale_resize.lock().unwrap().is_none());
    assert!(replacement.holds_grant());
    assert!(
        input.try_recv().is_err(),
        "the fenced resize reached the producer"
    );
    producer.push_output(b"still subscribed\r\n");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(TerminalFrame::Output { bytes }) = stream.next().await.unwrap() {
                assert_eq!(bytes, b"still subscribed\r\n");
                break;
            }
        }
    })
    .await
    .unwrap();
    stream.close().await.unwrap();
    replacement.detach(crate::data::terminal::DetachReason::User);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn squad_dispatch_follows_one_run_through_handoff_detach_reconnect_and_replacement() {
    use crate::command::instance::feeds::ContainerSlotEvent;
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::squad_dispatch_follows_one_run_through_handoff_detach_reconnect_and_replacement").await;
    let (leader, mut leader_input) = f.gateway.register(None);
    let history = (0..80)
        .map(|n| format!("leader history {n}\r\n"))
        .collect::<String>();
    leader.push_output(history.as_bytes());
    let mut app = f.app();
    attach(&mut app);
    wait(
        &mut app,
        "leader history in the production Squad slot",
        |app| {
            app.active_tab().container_slots.iter().any(|slot| {
                slot.step_name.starts_with("leader:")
                    && slot
                        .vt100_parser
                        .screen()
                        .contents()
                        .contains("leader history 79")
            })
        },
    );
    assert!(viewing(&app));
    let screen = app
        .active_tab_mut()
        .focused_slot_mut()
        .unwrap()
        .vt100_parser
        .screen_mut();
    screen.set_scrollback(10_000);
    assert!(
        screen.scrollback() > 40,
        "late attach did not replay scrollback"
    );
    assert!(screen.contents().contains("leader history 0"));
    screen.set_scrollback(0);
    assert!(viewing(&app));
    assert!(f.daemon.ops.control_holder(leader.id()).is_some());
    // The leader is not the viewer lifetime. No workflow exists yet.
    leader.exit(0);
    wait(
        &mut app,
        "explicit missing workflow state after leader exit",
        |app| {
            app.active_tab().container_slots.is_empty() && status(app).contains("No workflow state")
        },
    );
    assert!(viewing(&app));
    assert!(draw(&mut app, 160, 40).contains("No workflow state for this run yet"));
    f.gateway.state.lock().unwrap().workflow = Some(workflow(WorkflowPhase::Setup));
    wait(&mut app, "setup overview without a terminal", |app| {
        app.active_tab().shared.workflow.snapshot().view.is_some()
            && status(app).contains("Waiting for the next")
    });
    assert!(viewing(&app));
    assert!(draw(&mut app, 160, 40).contains("prepare workspace"));
    f.gateway.state.lock().unwrap().workflow = None;
    wait(&mut app, "authoritative workflow disappearance", |app| {
        app.active_tab().shared.workflow.snapshot().view.is_none()
            && status(app).contains("No workflow state")
    });
    f.gateway.state.lock().unwrap().workflow = Some(workflow(WorkflowPhase::Setup));
    wait(&mut app, "workflow restored", |app| {
        app.active_tab().shared.workflow.snapshot().view.is_some()
    });
    let (setup, _setup_input) = f.gateway.register(Some("setup"));
    setup.push_output(b"setup output\r\n");
    wait(&mut app, "setup terminal", |app| {
        app.active_tab()
            .container_slots
            .iter()
            .any(|slot| slot.step_name.starts_with("setup:"))
    });
    setup.exit(0);
    f.gateway
        .state
        .lock()
        .unwrap()
        .workflow
        .as_mut()
        .unwrap()
        .current_phase = WorkflowPhase::Main;
    // Siblings recorded with different agents: the viewer shows
    // each terminal's own record, never its own runtime or a placeholder.
    let (build, mut build_input) = f.gateway.register_as(
        Some("build"),
        "my-reviewer",
        Some(crate::data::config::runtime::RuntimeKind::BuiltinExperimental),
    );
    let (review, _review_input) = f.gateway.register_as(
        Some("review"),
        "codex",
        Some(crate::data::config::runtime::RuntimeKind::BuiltinExperimental),
    );
    build.push_output(b"build before attach\r\n");
    review.push_output(b"review before attach\r\n");
    wait(&mut app, "both parallel slots with replay", |app| {
        app.active_tab().container_slots.len() == 2
            && app.active_tab().container_slots.iter().all(|slot| {
                slot.vt100_parser
                    .screen()
                    .contents()
                    .contains("before attach")
            })
    });
    let recorded_frames = |app: &mut App| {
        for window in [
            tabs::ContainerWindowState::Maximized,
            tabs::ContainerWindowState::Minimized,
        ] {
            app.active_tab_mut().container_window_state = window;
            let screen = draw_rows(app, 160, 40);
            assert!(screen.contains("🔒 my-reviewer (microvm)"), "{screen}");
            assert!(screen.contains("🔒 codex (microvm)"), "{screen}");
            assert!(!screen.contains("(containerized)"), "{screen}");
            assert!(!screen.contains("attached agent"), "{screen}");
        }
        app.active_tab_mut().container_window_state = tabs::ContainerWindowState::Maximized;
    };
    recorded_frames(&mut app);
    assert!(f.daemon.ops.control_holder(build.id()).is_some());
    assert!(f.daemon.ops.control_holder(review.id()).is_some());
    let old_feeds = app.active_tab().shared.clone();
    let old_cancel = old_feeds.command_cancel.clone();
    app.active_tab_mut().workflow_overview_scroll_offset = 3;
    app.active_tab_mut().workflow_overview_hscroll_offset = 8;
    app.active_tab_mut().container_scroll_offset = 2;
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    assert!(old_cancel.is_cancelled());
    assert!(!viewing(&app));
    assert_eq!(
        app.active_tab().container_window_state,
        tabs::ContainerWindowState::Hidden
    );
    assert!(app.active_tab().last_container_summary.is_none());
    assert!(app.active_tab().shared.workflow.snapshot().view.is_none());
    assert_eq!(app.active_tab().workflow_overview_scroll_offset, 0);
    assert_eq!(app.active_tab().workflow_overview_hscroll_offset, 0);
    assert_eq!(app.active_tab().container_scroll_offset, 0);
    assert!(leader_input.try_recv().is_err());
    assert!(
        build_input.try_recv().is_err(),
        "Ctrl-\\ reached the producer"
    );
    assert_eq!(
        f.gateway.state.lock().unwrap().run.status,
        RunStatus::Running
    );
    assert_eq!(
        f.gateway.hub.get(build.id()).unwrap().state,
        crate::data::terminal::TerminalState::Open
    );
    old_feeds.container.push(ContainerSlotEvent::Launched {
        launch: crate::data::launch_metadata::LaunchMetadata::new(
            crate::data::launch_metadata::LaunchId::new(),
            crate::data::launch_metadata::LaunchFacts {
                subject: crate::data::launch_metadata::LaunchSubject::recorded_agent(
                    "fixture", None,
                ),
                step: Some("late".into()),
                ..Default::default()
            },
        ),
        io: None,
    });
    old_feeds
        .workflow
        .update_view(|view| *view = Some(Default::default()));
    app.active_tab_mut().drain_container_slot_events();
    assert!(!viewing(&app));
    // A reattach has a fresh generation and replays output written while away.
    build.push_output(b"while detached\r\n");
    attach(&mut app);
    // Immediate reattach: a fresh viewer token, the old one stays cancelled.
    assert!(viewing(&app));
    assert!(old_cancel.is_cancelled());
    assert!(!app.active_tab().shared.command_cancel.is_cancelled());
    wait(&mut app, "fresh replay after reattach", |app| {
        app.active_tab().container_slots.len() == 2
            && app.active_tab().container_slots.iter().any(|slot| {
                slot.vt100_parser
                    .screen()
                    .contents()
                    .contains("while detached")
            })
    });
    // The reattached windows are new launches described by the same records.
    recorded_frames(&mut app);
    // Lose both metadata and the socket. The last overview and screens stay.
    f.gateway.state.lock().unwrap().failed = true;
    f.daemon.streams.lock().unwrap().cancel();
    wait(&mut app, "explicit frozen daemon state", |app| {
        status(app).contains("daemon not reachable")
    });
    assert_eq!(app.active_tab().container_slots.len(), 2);
    assert!(app.active_tab().shared.workflow.snapshot().view.is_some());
    assert!(draw(&mut app, 160, 40).contains("view frozen"));
    // Recovery creates fresh emulators and requests bounded history again.
    *f.daemon.streams.lock().unwrap() = CancellationToken::new();
    f.gateway.state.lock().unwrap().failed = false;
    build.push_output(b"after daemon recovery\r\n");
    wait(&mut app, "recovered terminal and overview", |app| {
        status(app).contains("Following this run")
            && app.active_tab().container_slots.iter().any(|slot| {
                slot.vt100_parser
                    .screen()
                    .contents()
                    .contains("after daemon recovery")
            })
    });
    build.exit(0);
    review.exit(0);
    f.gateway
        .state
        .lock()
        .unwrap()
        .workflow
        .as_mut()
        .unwrap()
        .current_phase = WorkflowPhase::Teardown;
    let (teardown, _teardown_input) = f.gateway.register(Some("teardown"));
    teardown.push_output(b"teardown output\r\n");
    wait(&mut app, "teardown terminal in the same viewer", |app| {
        app.active_tab().container_slots.len() == 1
            && app.active_tab().container_slots[0]
                .step_name
                .starts_with("teardown:")
    });
    // A replacement run has a tempting terminal. The old viewer must end.
    let opens_before = f.gateway.state.lock().unwrap().opens.len();
    f.gateway.state.lock().unwrap().run.id = RunId::new();
    let (replacement, _replacement_input) = f.gateway.register(Some("replacement"));
    replacement.push_output(b"must not appear\r\n");
    wait(&mut app, "run replacement ends the viewer", |app| {
        !viewing(app)
    });
    assert!(app.active_tab().shared.workflow.snapshot().view.is_none());
    assert_eq!(f.gateway.state.lock().unwrap().opens.len(), opens_before);
    assert!(status(&app).contains("finished or was replaced"));
    assert_eq!(
        f.gateway.hub.get(replacement.id()).unwrap().state,
        crate::data::terminal::TerminalState::Open
    );
    drop(app);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_squad_switches_and_reattaches_without_taking_control() {
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::read_only_squad_switches_and_reattaches_without_taking_control").await;
    let (leader, mut leader_input) = f.gateway.register(None);
    leader.push_output(b"leader\r\n");
    let mut app = f.app();
    // Same production squad attach Dispatch path with the explicit viewer flag.
    app.spawn_command(
        Dispatch::<TuiCommandFrontend>::parse_command_box_input(
            "squad attach selected-task --read-only",
        )
        .unwrap(),
    );
    wait(&mut app, "read-only leader slot", |app| {
        app.active_tab().container_slots.len() == 1
            && app.active_tab().container_slots[0]
                .step_name
                .starts_with("leader:")
    });
    leader.exit(0);
    let (build, mut build_input) = f.gateway.register(Some("build"));
    let (review, mut review_input) = f.gateway.register(Some("review"));
    build.push_output(b"build\r\n");
    review.push_output(b"review\r\n");
    wait(&mut app, "parallel read-only slots", |app| {
        app.active_tab().container_slots.len() == 2
    });
    app.active_tab_mut().container_window_state = tabs::ContainerWindowState::Maximized;
    app.active_tab_mut().execution_phase = tabs::ExecutionPhase::Running {
        command: "squad attach".into(),
    };
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    let first = app.active_tab().focused_slot_idx;
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_ne!(app.active_tab().focused_slot_idx, first);
    press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Char('4'), KeyModifiers::CONTROL);
    assert!(!viewing(&app));
    app.spawn_command(
        Dispatch::<TuiCommandFrontend>::parse_command_box_input(
            "squad attach selected-task --read-only",
        )
        .unwrap(),
    );
    wait(&mut app, "reattached read-only slots", |app| {
        app.active_tab().container_slots.len() == 2
            && app
                .active_tab()
                .container_slots
                .iter()
                .all(|slot| !slot.step_name.is_empty())
    });
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    assert!(!viewing(&app));
    awman_test_support::wait_for("read-only socket detach", Duration::from_secs(5), || {
        (f.daemon.clients.load(Ordering::SeqCst) == 0).then_some(())
    });
    assert!(f
        .gateway
        .state
        .lock()
        .unwrap()
        .opens
        .iter()
        .all(|(_, options)| options.read_only && options.history));
    assert!(
        f.daemon
            .frames
            .lock()
            .unwrap()
            .iter()
            .all(|(_, frame)| matches!(frame, TerminalClientFrame::Detached { .. })),
        "read-only slot switch requested control/input/resize"
    );
    assert!(leader_input.try_recv().is_err());
    assert!(build_input.try_recv().is_err());
    assert!(review_input.try_recv().is_err());
    assert!(f.daemon.ops.control_holder(build.id()).is_none());
    assert!(f.daemon.ops.control_holder(review.id()).is_none());
    drop(app);
    f.finish().await;
}

#[tokio::test]
async fn run_and_workflow_snapshots_crossing_replacement_are_refused() {
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::run_and_workflow_snapshots_crossing_replacement_are_refused").await;
    let resolver = TaskRunResolver::new(
        Some(f.gateway.clone()),
        crate::data::config::env::EnvSnapshot::default(),
    );
    let pin = resolver.pin("selected-task").await.unwrap();
    let original = pin.run_id.clone().unwrap();
    let (_leader, _input) = f.gateway.register(None);
    f.gateway.state.lock().unwrap().replace_during_terminals = true;
    // A terminal listing that crossed a run replacement is never published.
    assert!(read_pinned_terminals(&resolver, &pin)
        .await
        .unwrap()
        .is_none());
    {
        let mut state = f.gateway.state.lock().unwrap();
        state.run.id = original.clone();
        state.workflow = Some(workflow(WorkflowPhase::Main));
        state.replace_during_workflow = true;
    }
    // Nor is a workflow state read across one.
    assert!(resolver.workflow_state(&pin).await.unwrap().is_none());
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn squad_detach_while_waiting_never_opens_a_late_terminal() {
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::squad_detach_while_waiting_never_opens_a_late_terminal").await;
    let mut app = f.app();
    attach(&mut app);
    wait(&mut app, "startup wait from production dispatch", |app| {
        app.active_tab().container_slots.is_empty()
            && status(app).contains("Waiting for agent terminal")
    });
    assert!(viewing(&app));
    let old = app.active_tab().shared.clone();
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    let (late, _input) = f.gateway.register(None);
    late.push_output(b"late leader\r\n");
    // Reattach waits for the cancelled local command to release its session.
    // Its old end_attach/drop lease must not cancel the new generation.
    attach(&mut app);
    old.workflow
        .update_view(|view| *view = Some(Default::default()));
    wait(&mut app, "new viewer survives older completion", |app| {
        app.active_tab().container_slots.iter().any(|slot| {
            slot.step_name.starts_with("leader:")
                && slot
                    .vt100_parser
                    .screen()
                    .contents()
                    .contains("late leader")
        })
    });
    assert!(!app.active_tab().shared.command_cancel.is_cancelled());
    assert!(app.active_tab().shared.workflow.snapshot().view.is_none());
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    awman_test_support::wait_for("cancelled viewer cleanup", Duration::from_secs(5), || {
        (f.daemon.clients.load(Ordering::SeqCst) == 0).then_some(())
    });
    old.container.push(
        crate::command::instance::feeds::ContainerSlotEvent::Launched {
            launch: crate::data::launch_metadata::LaunchMetadata::new(
                crate::data::launch_metadata::LaunchId::new(),
                crate::data::launch_metadata::LaunchFacts {
                    subject: crate::data::launch_metadata::LaunchSubject::recorded_agent(
                        "fixture", None,
                    ),
                    step: Some("late".into()),
                    ..Default::default()
                },
            ),
            io: None,
        },
    );
    app.tick_all_tabs();
    assert!(!viewing(&app));
    assert!(app.active_tab().shared.workflow.snapshot().view.is_none());
    assert_eq!(
        f.gateway.hub.get(late.id()).unwrap().state,
        crate::data::terminal::TerminalState::Open
    );
    drop(app);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_viewer_times_out_before_its_first_terminal() {
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::workflow_viewer_times_out_before_its_first_terminal").await;
    let mut app = f.app();
    attach(&mut app);
    awman_test_support::wait_for("bounded startup timeout", Duration::from_secs(15), || {
        app.tick_all_tabs();
        (!viewing(&app) && status(&app).contains("did not start within")).then_some(())
    });
    assert!(app.active_tab().container_slots.is_empty());
    assert_eq!(f.daemon.clients.load(Ordering::SeqCst), 0);
    drop(app);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_engine_shows_the_fatal_dialog_and_the_viewer_still_detaches_locally() {
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::lost_engine_shows_the_fatal_dialog_and_the_viewer_still_detaches_locally").await;
    let (leader, _input) = f.gateway.register(None);
    leader.push_output(b"last screen before loss\r\n");
    let mut app = f.app();
    let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
    app.backend = Arc::new(LossBackend(app.backend.clone(), lost.clone()));
    attach(&mut app);
    wait(&mut app, "viewer before complete backend loss", |app| {
        app.active_tab().container_slots.iter().any(|slot| {
            slot.step_name.starts_with("leader:")
                && slot
                    .vt100_parser
                    .screen()
                    .contents()
                    .contains("last screen before loss")
        })
    });
    lost.store(true, Ordering::SeqCst);
    app.tick_all_tabs();
    // A lost engine keeps today's fatal policy on every ordinary tab.
    assert!(matches!(app.active_dialog, Some(Dialog::FatalError { .. })));
    assert!(app.remote_view.fatal_exit_code().is_some());
    // The detach shortcut is routed before that dialog and ends only the
    // local viewer: the daemon-owned terminal stays open.
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    app.tick_all_tabs();
    assert!(!viewing(&app));
    assert!(matches!(app.active_dialog, Some(Dialog::FatalError { .. })));
    assert!(app.active_tab().container_slots.is_empty());
    assert!(app.active_tab().shared.workflow.snapshot().view.is_none());
    assert_eq!(
        f.gateway.hub.get(leader.id()).unwrap().state,
        crate::data::terminal::TerminalState::Open
    );
    drop(app);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// hygiene-allow(H3): proving the queue stays bounded while the producer keeps writing needs real elapsed time after the budget is reached; there is no event to wait for when nothing more may happen.
async fn an_undrained_slot_bounds_its_queue_and_still_detaches() {
    use crate::command::instance::feeds::SLOT_OUTPUT_BUDGET;
    let f = Fixture::new("frontend::tui::contracts::squad_follow::daemon_journey::an_undrained_slot_bounds_its_queue_and_still_detaches").await;
    let (leader, _input) = f.gateway.register(None);
    leader.push_output(b"before flood\r\n");
    let mut app = f.app();
    attach(&mut app);
    wait(&mut app, "leader slot is live", |app| {
        app.active_tab().container_slots.iter().any(|slot| {
            slot.step_name.starts_with("leader:")
                && slot
                    .vt100_parser
                    .screen()
                    .contents()
                    .contains("before flood")
        })
    });
    // The presenter stops draining (no ticks) while the producer writes many
    // times the budget.
    let line = format!("{}\r\n", "x".repeat(1022));
    let chunk = line.repeat(16);
    for _ in 0..(8 * SLOT_OUTPUT_BUDGET / chunk.len()) {
        leader.push_output(chunk.as_bytes());
    }
    let queued = || {
        app.active_tab()
            .container_slots
            .iter()
            .find(|slot| slot.step_name.starts_with("leader:"))
            .and_then(|slot| slot.container_stdout_rx.as_ref())
            .map_or(0, |rx| rx.queued())
    };
    awman_test_support::wait_for(
        "the bridge fills its budget",
        Duration::from_secs(8),
        || (queued() >= SLOT_OUTPUT_BUDGET).then_some(()),
    );
    std::thread::sleep(Duration::from_millis(300));
    let bound = SLOT_OUTPUT_BUDGET + 64 * 1024;
    assert!(queued() <= bound, "queued {} > {bound}", queued());
    press(&mut app, KeyCode::Char('\\'), KeyModifiers::CONTROL);
    wait(&mut app, "detach while the slot was stalled", |app| {
        !viewing(app)
    });
    awman_test_support::wait_for("stalled viewer cleanup", Duration::from_secs(5), || {
        (f.daemon.clients.load(Ordering::SeqCst) == 0).then_some(())
    });
    drop(app);
    f.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// hygiene-allow(H3): proving the queue stays bounded while the producer keeps writing needs real elapsed time after the budget is reached; there is no event to wait for when nothing more may happen.
async fn the_remote_presenter_slot_reports_lag_once_and_bounds_its_queue() {
    use crate::command::instance::feeds::SLOT_OUTPUT_BUDGET;
    let f = Fixture::with_hub(
        "frontend::tui::contracts::squad_follow::daemon_journey::the_remote_presenter_slot_reports_lag_once_and_bounds_its_queue",
        crate::engine::terminal_hub::TerminalHubConfig {
            subscriber_capacity: 4,
            ..Default::default()
        },
    )
    .await;
    let (producer, _input) = f.gateway.register(None);
    let stop = CancellationToken::new();
    let (mut io, status_log) = crate::command::instance::remote::spawn_slot_subscription(
        f.gateway.endpoint.clone(),
        producer.id().clone(),
        stop.clone(),
    );
    producer.push_output(b"first\r\n");
    awman_test_support::wait_for("the slot is live", Duration::from_secs(5), || {
        io.stdout_rx.try_recv().ok().map(|_| ())
    });
    // The presenter stalls while the producer writes many times the budget.
    let chunk = format!("{}\r\n", "z".repeat(16_000));
    for _ in 0..(6 * SLOT_OUTPUT_BUDGET / chunk.len()) {
        producer.push_output(chunk.as_bytes());
    }
    awman_test_support::wait_for("the slot fills its budget", Duration::from_secs(8), || {
        (io.stdout_rx.queued() >= SLOT_OUTPUT_BUDGET).then_some(())
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(io.stdout_rx.queued() <= SLOT_OUTPUT_BUDGET + 64 * 1024);
    // The presenter drains again: the hub's lag recovery reaches the slot and
    // the user is told once.
    let lagged = || {
        status_log
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.text == crate::command::terminals::LAGGED_MESSAGE)
            .count()
    };
    awman_test_support::wait_for("the lag notice", Duration::from_secs(8), || {
        while io.stdout_rx.try_recv().is_ok() {}
        (lagged() > 0).then_some(())
    });
    producer.push_output(b"after recovery\r\n");
    awman_test_support::wait_for("live output after recovery", Duration::from_secs(5), || {
        let mut seen = false;
        while let Ok(bytes) = io.stdout_rx.try_recv() {
            seen |= String::from_utf8_lossy(&bytes).contains("after recovery");
        }
        seen.then_some(())
    });
    assert_eq!(lagged(), 1);
    stop.cancel();
    awman_test_support::wait_for("slot viewer cleanup", Duration::from_secs(5), || {
        (f.daemon.clients.load(Ordering::SeqCst) == 0).then_some(())
    });
    f.finish().await;
}
