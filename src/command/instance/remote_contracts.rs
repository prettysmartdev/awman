//! Reconnect and dialog contracts against the production frame reducer.
//! Private component state; no host environment, daemon, or network is used.
use super::*;

#[test]
fn explicit_terminal_claim_sizes_coalesce_while_the_view_cannot_send() {
    let (io, mut pipes) = slot_channels();
    let sender = io.claim_tx.as_ref().unwrap();
    for cols in 80..180 {
        sender.send(Some((cols, 24))).unwrap();
    }
    assert!(pipes.claim_rx.has_changed().unwrap());
    assert_eq!(*pipes.claim_rx.borrow_and_update(), Some((179, 24)));
    assert!(!pipes.claim_rx.has_changed().unwrap());
}
use crate::data::{
    annotations::Annotations,
    dialog::DialogRequest,
    frontend_protocol::{FrontendKindWire, HelloEnv, FRONTEND_SUBPROTOCOL},
    instance_snapshot::{
        LabelColorWire, SessionView, SquadHealthWire, StatusLine, TabLabelWire, YoloState,
    },
    session::{SessionType, StaticGitRootResolver},
    workflow_state::CountdownKind,
};
use awman_test_support::{TestCase, TestSandbox};

fn env_for(root: &Path) -> EnvSnapshot {
    EnvSnapshot::from_full_env(
        [
            ("HOME".into(), root.join("home").display().to_string()),
            (
                "AWMAN_HOME".into(),
                root.join("home/.awman").display().to_string(),
            ),
            ("PATH".into(), String::new()),
        ]
        .into(),
    )
}
fn unit(id: &'static str) -> Unit {
    let sandbox = TestSandbox::for_test(TestCase::component(id));
    let root = sandbox.work().to_path_buf();
    std::fs::create_dir_all(root.join("home/.awman")).unwrap();
    std::fs::create_dir_all(root.join("repo")).unwrap();
    let (outbound, outbound_rx) = tokio::sync::mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        instance_id: InstanceId::new(),
        pid: 42,
        role: FrontendRole::Primary,
        address: root.join("no-daemon.sock"),
        catalogue: CommandCatalogue::get(),
        env: env_for(&root),
        hello: hello_for(&root, FrontendRole::Primary),
        state: Mutex::new(State::default()),
        outbound,
        stop: CancellationToken::new(),
        next_ticket: AtomicU64::new(1),
        reconnects: AtomicU64::new(0),
        present_engine_tabs: false,
        runtime: tokio::runtime::Handle::current(),
    });
    Unit {
        _sandbox: sandbox,
        root,
        backend: Arc::new(RemoteInstanceBackend { shared }),
        outbound: outbound_rx,
    }
}
fn hello_for(root: &Path, role: FrontendRole) -> Hello {
    let home = root.join("home");
    Hello {
        access: Default::default(),
        protocol: FRONTEND_SUBPROTOCOL.into(),
        build: "test-build".into(),
        kind: FrontendKindWire::Tui,
        role,
        annotations: Annotations::try_from_pairs([("rex/session", "s1")]).unwrap(),
        cwd: root.join("repo"),
        argv: vec!["awman".into()],
        env: HelloEnv::from_pairs([
            ("HOME", home.display().to_string()),
            ("AWMAN_HOME", home.join(".awman").display().to_string()),
            ("PATH", "/usr/bin:/bin".to_string()),
        ]),
        term_size: TermSize {
            cols: 100,
            rows: 30,
        },
        stdin_is_tty: true,
        stdout_is_tty: true,
        view: None,
        resume: None,
    }
}
fn session_at(root: &Path) -> Session {
    let cwd = root.join("repo");
    Session::open(
        cwd.clone(),
        &StaticGitRootResolver::new(cwd),
        SessionOpenOptions {
            env: Some(env_for(root)),
            ..Default::default()
        },
    )
    .unwrap()
}
fn session_spec(root: &Path) -> InitialTabSpec {
    InitialTabSpec::Session {
        session: session_at(root),
        fatal_startup_error: false,
        pty_size: (100, 30),
    }
}
struct Unit {
    _sandbox: TestSandbox,
    root: PathBuf,
    backend: Arc<RemoteInstanceBackend>,
    outbound: UnboundedReceiver<Outbound>,
}
impl Unit {
    fn frame(&self, frame: EngineFrame) {
        let shared = &self.backend.shared;
        let mut state = shared.lock();
        handle_frame(shared, &mut state, 0, frame);
    }
    fn delta(&self, delta: InstanceDelta) {
        self.frame(EngineFrame::Delta(delta));
    }
    fn welcome(&self, snapshot: InstanceSnapshot) {
        let shared = &self.backend.shared;
        let mut state = shared.lock();
        resync(shared, &mut state, snapshot);
    }
    #[doc = " Frames the presenter side produced: queued ones and polled inputs."]
    fn sent(&mut self) -> Vec<FrontendFrame> {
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
fn slot(step_name: &str, terminal: Option<TerminalId>) -> SlotSnapshot {
    SlotSnapshot {
        placement: None,
        slot_id: SlotId(uuid::Uuid::new_v4()),
        step_name: step_name.into(),
        agent_display_name: "claude".into(),
        model: Some("opus".into()),
        container_name: String::new(),
        terminal_id: terminal,
        acp: None,
        started_at: awman_time::Utc::now(),
        stats: None,
        program_status: None,
        stuck: false,
        countdown_kind: CountdownKind::default(),
        yolo: None,
        sandboxed: false,
        phase_step_title: None,
        dormant: false,
        // An older daemon's slot: identity only in the legacy fields.
        launch: None,
    }
}
fn tab_snapshot(root: &Path, tab_id: TabId, slots: Vec<SlotSnapshot>) -> TabSnapshot {
    let cwd = root.join("repo");
    TabSnapshot {
        open_request_id: None,
        tab_id,
        session: SessionView {
            session_id: SessionId::new(),
            session_type: SessionType::Local {
                workdir: cwd.clone(),
            },
            cwd: cwd.clone(),
            git_root: cwd,
            default_agent: None,
            labels: Default::default(),
        },
        kind: TabKindWire::Normal,
        label: TabLabelWire {
            text: "repo".into(),
            color: LabelColorWire::Running,
        },
        execution_phase: ExecutionPhase::Running {
            command: "ready".into(),
        },
        current_workflow: None,
        current_container: None,
        workflow: None,
        workflow_invocation_id: None,
        context_path: None,
        worktree_path: None,
        slots,
        focused_slot: None,
        yolo: None,
        yolo_mode: true,
        stuck: false,
        git_summary: None,
        status_log: vec![StatusLine {
            level: MessageLevel::Info,
            text: "checking".into(),
        }],
        agents_dashboard: None,
        last_container_summary: None,
        annotations: Annotations::new(),
        project_id: None,
        closable: true,
        submittable: true,
        close_refusal: None,
        closing: None,
    }
}
fn instance_snapshot(tabs: Vec<TabSnapshot>) -> InstanceSnapshot {
    InstanceSnapshot {
        state_seq: 0,
        instance_id: InstanceId::new(),
        created_at: awman_time::Utc::now(),
        annotations: Annotations::new(),
        primary_frontend_kind: Some(FrontendKindWire::Tui),
        frontends: Vec::new(),
        tabs,
        active_tab_hint: None,
        squad_health: SquadHealthWire::Running,
        pending_dialogs: Vec::new(),
        running_jobs: 1,
        projects: Default::default(),
        squad: None,
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_requests_survive_sequential_container_replacement() {
    let mut unit = unit(
        "command::instance::remote::contracts::workflow_requests_survive_sequential_container_replacement",
    );
    let tab_id = TabId::new();
    let leader = slot("leader", None);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![leader.clone()],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let requests = tab
        .feeds
        .container
        .events
        .lock()
        .unwrap()
        .iter()
        .find_map(|event| match event {
            ContainerSlotEvent::EngineAttached { requests, .. } => requests.clone(),
            _ => None,
        })
        .expect("workflow request channel");

    // Ctrl-W can already be queued when the daemon publishes a new container.
    requests
        .send(EngineRequest::OpenControlBoard {
            step_name: String::new(),
            launch_id: Some(leader.launch_metadata().launch_id),
        })
        .unwrap();
    unit.delta(InstanceDelta::SlotExited {
        tab_id: tab_id.clone(),
        slot_id: leader.slot_id,
        exit_code: None,
        final_screen: None,
        retired: false,
    });
    unit.delta(InstanceDelta::SlotLaunched {
        tab_id: tab_id.clone(),
        slot: slot("final", None),
    });
    assert!(
        unit.sent().iter().any(|frame| matches!(frame,
        FrontendFrame::WorkflowRequest { tab_id: id, request: WorkflowRequestWire::OpenControlBoard { launch_id: Some(launch_id), .. } } if id == &tab_id && *launch_id == leader.launch_metadata().launch_id)),
        "a container replacement must not retarget a queued Ctrl-W"
    );

    // The presenter may still hold its original sender while processing the
    // final board and reading output. It must stay usable for this whole run.
    requests
        .send(EngineRequest::OpenControlBoard {
            step_name: "final".into(),
            launch_id: None,
        })
        .expect("the running workflow must retain its request channel");
    assert!(unit.sent().iter().any(|frame| matches!(frame,
        FrontendFrame::WorkflowRequest { request: WorkflowRequestWire::OpenControlBoard { step_name, .. }, .. }
            if step_name == "final")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_sequential_replacement_reattaches_workflow_requests() {
    let mut unit = unit(
        "command::instance::remote::contracts::dynamic_sequential_replacement_reattaches_workflow_requests",
    );
    let tab_id = TabId::new();
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![slot("", None)],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let events = tab.feeds.container.events.clone();
    events.lock().unwrap().clear();
    let next = slot("leader", None);
    unit.delta(InstanceDelta::SlotLaunched { tab_id, slot: next });
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    let requests = queued.iter().find_map(|event| match event {
        ContainerSlotEvent::EngineAttached {
            requests: Some(requests),
            ..
        } => Some(requests),
        _ => None,
    });
    let requests = requests.expect("the replacement slot must attach Ctrl-W");
    requests
        .send(EngineRequest::OpenControlBoard {
            step_name: "leader".into(),
            launch_id: None,
        })
        .unwrap();
    assert ! (unit . sent () . iter () . any (| frame | matches ! (frame , FrontendFrame :: WorkflowRequest { request : WorkflowRequestWire :: OpenControlBoard { step_name, .. } , .. } if step_name == "leader")));
    tab.feeds.signals.touch_user_for_step(Some("build"));
    assert ! (unit . sent () . iter () . any (| frame | matches ! (frame , FrontendFrame :: Activity { step_name : Some (step_name) , .. } if step_name == "build")));
    tab.feeds.signals.touch_user_for_step(Some("test"));
    assert ! (unit . sent () . iter () . any (| frame | matches ! (frame , FrontendFrame :: Activity { step_name : Some (step_name) , .. } if step_name == "test")) , "changing slots must bypass the activity throttle");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attaching_mid_parallel_group_stashes_the_backbone_before_step_slots() {
    let unit = unit(
        "command::instance::remote::contracts::attaching_mid_parallel_group_stashes_the_backbone_before_step_slots",
    );
    let tab_id = TabId::new();
    let mut backbone = slot("", None);
    backbone.dormant = true;
    let step = slot("build", None);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id,
        vec![backbone, step],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let events: Vec<_> = tab
        .feeds
        .container
        .events
        .lock()
        .unwrap()
        .drain(..)
        .collect();
    let group = events
        .iter()
        .position(|event| matches!(event, ContainerSlotEvent::GroupStarted))
        .expect("the snapshot must announce the parallel group");
    let step = events . iter () . position (| event | matches ! (event , ContainerSlotEvent :: Launched { launch , .. } if launch.facts.step.as_deref() == Some("build"))) . expect ("the parallel step must launch") ;
    assert!(group < step, "the TUI must stash the backbone first");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_reconciles_parallel_transitions_and_cleared_reports() {
    use crate::data::program_status::{EffectiveStatus, ProgramState};
    let unit = unit(
        "command::instance::remote::contracts::reconnect_reconciles_parallel_transitions_and_cleared_reports",
    );
    let tab_id = TabId::new();
    let backbone = slot("", None);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![backbone.clone()],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let events = tab.feeds.container.events.clone();
    events.lock().unwrap().clear();
    let mut dormant = backbone;
    dormant.dormant = true;
    let mut step = slot("build", None);
    step.program_status = Some(EffectiveStatus {
        state: ProgramState::Done,
        kind: None,
        progress: None,
        msg: None,
        app: None,
        id: None,
    });
    step.yolo = Some(YoloState {
        generation: 0,
        step_name: "build".into(),
        remaining_secs: 5,
        kind: CountdownKind::AgentDone,
    });
    let group = tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![dormant.clone(), step.clone()],
    );
    unit.welcome(instance_snapshot(vec![group.clone()]));
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    let group_started = queued
        .iter()
        .position(|event| matches!(event, ContainerSlotEvent::GroupStarted))
        .unwrap();
    let launched = queued . iter () . position (| event | matches ! (event , ContainerSlotEvent :: Launched { launch , .. } if launch.facts.step.as_deref() == Some("build"))) . unwrap () ;
    assert!(group_started < launched);
    assert ! (queued . iter () . any (| event | matches ! (event , ContainerSlotEvent :: Reported { step_name , status : Some (_), .. } if step_name == "build")));
    assert ! (queued . iter () . any (| event | matches ! (event , ContainerSlotEvent :: YoloTick { step_name , remaining_secs : 5, .. } if step_name == "build")));
    let mut cleared = group;
    cleared.slots[1].program_status = None;
    cleared.slots[1].yolo = None;
    cleared.slots[1].container_name = "replacement-container".into();
    unit.welcome(instance_snapshot(vec![cleared]));
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    assert ! (queued . iter () . any (| event | matches ! (event , ContainerSlotEvent :: Reported { step_name , status : None, .. } if step_name == "build")));
    assert ! (queued . iter () . any (| event | matches ! (event , ContainerSlotEvent :: YoloFinished { step_name, .. } if step_name == "build")));
    assert ! (queued . iter () . any (| event | matches ! (event , ContainerSlotEvent :: ContainerName { step_name , container_name, .. } if step_name == "build" && container_name == "replacement-container")));
    let replacement = slot("review", None);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id,
        vec![replacement],
    )]));
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    let group_finished = queued
        .iter()
        .position(|event| matches!(event, ContainerSlotEvent::GroupFinished))
        .unwrap();
    let launched = queued
        .iter()
        .position(|event| matches!(event, ContainerSlotEvent::SequentialLaunched { .. }))
        .unwrap();
    assert!(
        group_finished < launched,
        "restore the backbone before replacing it"
    );
    assert ! (queued . iter () . all (| event | ! matches ! (event , ContainerSlotEvent :: Launched { launch , .. } if launch.facts.step.as_deref() == Some("review"))) , "the next sequential step must not become a parallel slot");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_retires_missing_sequential_slots_and_fences_countdown_flags() {
    let mut unit = unit("command::instance::remote::contracts::reconnect_retires_missing_sequential_slots_and_fences_countdown_flags");
    let tab_id = TabId::new();
    let backbone = slot("", None);
    let mut current = tab_snapshot(&unit.root, tab_id.clone(), vec![backbone.clone()]);
    current.yolo = Some(YoloState {
        generation: 1,
        step_name: "leader".into(),
        remaining_secs: 5,
        kind: CountdownKind::AgentDone,
    });
    unit.welcome(instance_snapshot(vec![current.clone()]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected daemon tab");
    };
    tab.feeds.container.events.lock().unwrap().clear();
    tab.feeds.yolo_cancel_flag.store(true, Ordering::SeqCst);
    current.yolo.as_mut().unwrap().generation = 2;
    unit.welcome(instance_snapshot(vec![current.clone()]));
    assert!(!tab.feeds.yolo_cancel_flag.load(Ordering::SeqCst));
    assert!(unit
        .sent()
        .iter()
        .all(|frame| !matches!(frame, FrontendFrame::CancelCountdown { .. })));
    current.slots.clear();
    current.yolo = None;
    unit.welcome(instance_snapshot(vec![current]));
    let events = tab.feeds.container.events.lock().unwrap();
    assert!(events.iter().any(|event| matches!(event,
        ContainerSlotEvent::SequentialRetired { launch_id } if *launch_id == backbone.launch_metadata().launch_id
    )));
    assert!(tab.feeds.yolo_state.lock().unwrap().is_none());
}

#[tokio::test]
async fn uncertain_outbound_mutations_are_resolved_without_retransmission() {
    let mut unit = unit("command::instance::remote::contracts::uncertain_outbound_mutations_are_resolved_without_retransmission");
    let tab_id = TabId::new();
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        Vec::new(),
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected daemon tab");
    };
    let (reply, result) = std::sync::mpsc::channel();
    let (run, _, _) = new_run(tab.feeds);
    unit.backend.shared.lock().tabs[0].pending = Some(PendingSubmit {
        run,
        saw_yolo_mode: false,
        expected_command: "exec workflow".into(),
        reply,
    });
    // The reconnect snapshot did not confirm the attempted submission.
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        Vec::new(),
    )]));
    discard_uncertain_requests(
        &mut unit.backend.shared.lock(),
        [
            Outbound::Frame(FrontendFrame::Submit {
                tab_id: tab_id.clone(),
                input: SubmitInput::Argv {
                    args: vec!["exec".into(), "workflow".into()],
                },
                pty_size: TermSize { cols: 80, rows: 24 },
            }),
            Outbound::Frame(FrontendFrame::CancelCountdown {
                tab_id,
                step_name: None,
                generation: Some(1),
            }),
        ]
        .into_iter(),
    );
    assert!(result
        .try_recv()
        .expect("uncertain submit wakes the caller")
        .is_err());
    assert!(unit.backend.shared.lock().tabs[0].pending.is_none());
    assert!(unit.backend.poll().iter().any(|event| matches!(event,
        BackendEvent::Notice { text, .. } if text.contains("before retrying")
    )));
    assert!(unit.sent().iter().all(|frame| !matches!(
        frame,
        FrontendFrame::Submit { .. } | FrontendFrame::CancelCountdown { .. }
    )));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_dialogs_late_response_cannot_answer_the_next_dialog() {
    let mut unit = unit(
        "command::instance::remote::contracts::a_closed_dialogs_late_response_cannot_answer_the_next_dialog",
    );
    let tab_id = TabId::new();
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![slot("", None)],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let StartupRun::Started(run) = tab.startup else {
        panic!("expected a bound run");
    };
    let first = DialogId::new();
    let next = DialogId::new();
    let request = || DialogRequest::YesNo {
        title: "Continue?".into(),
        body: "Proceed".into(),
    };
    unit.frame(EngineFrame::DialogRequest {
        dialog_id: first.clone(),
        tab_id: tab_id.clone(),
        request: request(),
    });
    let _ = run.feeds.dialog_request_rx.try_recv().unwrap();
    unit.frame(EngineFrame::DialogClosed {
        dialog_id: first,
        answered_by: AnsweredBy::Api,
    });
    unit.frame(EngineFrame::DialogRequest {
        dialog_id: next.clone(),
        tab_id,
        request: request(),
    });
    assert!(run.feeds.dialog_request_rx.try_recv().is_err());
    run.feeds
        .dialog_response_tx
        .send(DialogResponse::Yes)
        .unwrap();
    assert!(
        unit.sent()
            .iter()
            .all(|frame| !matches!(frame, FrontendFrame::DialogResponse { .. })),
        "the old answer must be discarded while the close is pending"
    );
    assert!(unit
        .backend
        .poll()
        .iter()
        .any(|event| matches!(event, BackendEvent::DialogClosed { .. })));
    assert!(
        run.feeds.dialog_request_rx.try_recv().is_err(),
        "the next dialog must stay deferred while the view handles the old close"
    );
    unit.backend.poll();
    let _ = run
        .feeds
        .dialog_request_rx
        .try_recv()
        .expect("the next dialog arrives after the close");
    run.feeds
        .dialog_response_tx
        .send(DialogResponse::No)
        .unwrap();
    assert ! (unit . sent () . iter () . any (| frame | matches ! (frame , FrontendFrame :: DialogResponse { dialog_id , response : DialogResponse :: No } if dialog_id == & next)));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_acknowledges_a_submitted_workflow_from_its_snapshot_slot() {
    let unit = unit(
        "command::instance::remote::contracts::reconnect_acknowledges_a_submitted_workflow_from_its_snapshot_slot",
    );
    let tab_id = TabId::new();
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        Vec::new(),
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    let (run, _, _) = new_run(tab.feeds.clone());
    unit.backend.shared.lock().tabs[0].pending = Some(PendingSubmit {
        run,
        saw_yolo_mode: false,
        expected_command: "exec workflow".into(),
        reply: reply_tx,
    });
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![slot("", None)],
    )]));
    assert!(reply_rx.try_recv().is_err());
    let mut running = tab_snapshot(&unit.root, tab_id, vec![slot("build", None)]);
    running.execution_phase = ExecutionPhase::Running {
        command: "exec workflow".into(),
    };
    unit.welcome(instance_snapshot(vec![running]));
    let ack = reply_rx
        .try_recv()
        .expect("snapshot must accept the submit")
        .unwrap();
    // An older daemon's slot: the agent comes from that slot's own
    // recorded name; its runtime stays unknown (no `sandboxed` guess).
    assert_eq!(ack.launch.facts.subject.label(), Some("claude"));
    assert_eq!(ack.launch.facts.runtime, None);
    assert!(ack.display.unattended);
    assert!(unit.backend.shared.lock().tabs[0].run.is_some());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exit_frame_delivers_its_final_screen_before_closing_the_slot() {
    let unit = unit(
        "command::instance::remote::contracts::an_exit_frame_delivers_its_final_screen_before_closing_the_slot",
    );
    let tab_id = TabId::new();
    let backbone = slot("", None);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![backbone.clone()],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let StartupRun::Started(mut run) = tab.startup else {
        panic!("expected a bound run");
    };
    let output = unit.backend.shared.lock().tabs[0]
        .run
        .as_ref()
        .unwrap()
        .slots
        .get(&backbone.slot_id)
        .unwrap()
        .output
        .clone();
    unit.delta(InstanceDelta::SlotExited {
        tab_id,
        slot_id: backbone.slot_id,
        exit_code: Some(0),
        final_screen: Some(b"final grid".to_vec()),
        retired: false,
    });
    assert_eq!(run.slot_io.stdout_rx.try_recv().unwrap(), b"final grid");
    assert!(output.lock().unwrap().send_live(b"late frame".to_vec()));
    assert!(run.slot_io.stdout_rx.try_recv().is_err());
    assert!(tab
        .feeds
        .container
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(
            event,
            ContainerSlotEvent::SequentialExited { exit_code: 0, .. }
        )));
}

#[tokio::test]
async fn activity_during_a_board_bypasses_throttle_and_deferred_activity_is_retained() {
    let mut unit = unit(
        "command::instance::remote::contracts::activity_during_a_board_bypasses_throttle_and_deferred_activity_is_retained",
    );
    let tab_id = TabId::new();
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![slot("", None)],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected tab")
    };
    tab.feeds.signals.touch_user();
    assert!(unit
        .sent()
        .iter()
        .any(|f| matches!(f, FrontendFrame::Activity { .. })));
    tab.feeds.signals.touch_user();
    assert!(!unit
        .sent()
        .iter()
        .any(|f| matches!(f, FrontendFrame::Activity { .. })));
    {
        let mut state = unit.backend.shared.lock();
        state.tabs[0].last_activity_sent = Some(Instant::now() - ACTIVITY_INTERVAL);
    }
    assert!(
        unit.sent()
            .iter()
            .any(|f| matches!(f, FrontendFrame::Activity { .. })),
        "a throttled final keystroke must eventually reach the daemon"
    );
    unit.frame(EngineFrame::DialogRequest {
        dialog_id: DialogId::new(),
        tab_id,
        request: DialogRequest::WorkflowStepConfirm(
            crate::command::prompts::workflow_step_confirm("plan", "build"),
        ),
    });
    tab.feeds.signals.touch_user();
    assert!(
        unit.sent()
            .iter()
            .any(|f| matches!(f, FrontendFrame::Activity { .. })),
        "touching a board must immediately prevent automatic dismissal"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_detach_barrier_keeps_late_deltas_and_completion_on_retired_feeds() {
    let mut unit = unit(
        "command::instance::remote::contracts::viewer_detach_barrier_keeps_late_deltas_and_completion_on_retired_feeds",
    );
    let tab_id = TabId::new();
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![slot("leader", None)],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected daemon tab");
    };
    let mut presenter = tab.feeds;
    let retired = presenter.clone();
    presenter.detach();
    let session_id = tab.session.id();
    // A cancelled run that was not a viewer is never a barrier: the
    // next submit is not held up and registers no completion waiter.
    unit.backend.shared.lock().tabs[0]
        .run
        .as_mut()
        .unwrap()
        .viewer = false;
    unit.backend.finish_cancelled_viewer(&session_id).unwrap();
    assert!(unit.backend.shared.lock().tabs[0]
        .run
        .as_ref()
        .unwrap()
        .finish_waiters
        .is_empty());
    unit.backend.shared.lock().tabs[0]
        .run
        .as_mut()
        .unwrap()
        .viewer = true;
    let backend = unit.backend.clone();
    // An ordinary command (not another viewer) must also wait for the
    // detached viewer's final frames on the transport driver.
    let next_feeds = presenter.clone();
    let barrier = std::thread::spawn(move || {
        backend.submit(SubmitRequest {
            session_id,
            lease_id: None,
            parsed: crate::command::dispatch::parsed_input::parse("ready", CommandCatalogue::get())
                .unwrap(),
            feeds: next_feeds,
            pty_size: (80, 24),
            viewer: false,
        })
    });
    awman_test_support::wait_for(
        "the detached viewer's completion barrier",
        Duration::from_secs(5),
        || {
            let state = unit.backend.shared.lock();
            (!state.tabs[0]
                .run
                .as_ref()
                .unwrap()
                .finish_waiters
                .is_empty())
            .then_some(())
        },
    );
    unit.delta(InstanceDelta::Workflow {
        tab_id: tab_id.clone(),
        view: Some(Default::default()),
        invocation_id: Some(uuid::Uuid::new_v4()),
        context_path: None,
        worktree_path: None,
    });
    unit.delta(InstanceDelta::SlotLaunched {
        tab_id: tab_id.clone(),
        slot: slot("late-old-step", None),
    });
    assert!(presenter.workflow.snapshot().view.is_none());
    assert!(presenter.container.events.lock().unwrap().is_empty());
    assert!(retired.workflow.snapshot().view.is_some());
    assert!(
        !barrier.is_finished(),
        "late deltas are not the completion barrier"
    );
    unit.frame(EngineFrame::CommandFinished {
        tab_id: tab_id.clone(),
        result: crate::data::frontend_protocol::CommandResultWire {
            automation: None,
            exit_code: 0,
            outcome: None,
            error: None,
        },
    });
    awman_test_support::wait_for(
        "ordinary submit after the viewer completion",
        Duration::from_secs(5),
        || {
            unit.backend.shared.lock().tabs[0]
                .pending
                .is_some()
                .then_some(())
        },
    );
    unit.delta(InstanceDelta::YoloMode {
        tab_id: tab_id.clone(),
        on: false,
    });
    unit.delta(InstanceDelta::SlotLaunched {
        tab_id: tab_id.clone(),
        slot: slot("ready", None),
    });
    let submitted = barrier.join().unwrap().unwrap();
    assert!(unit.sent().iter().any(|frame| matches!(frame, FrontendFrame::Cancel { tab_id: id, repeat: false } if id == &tab_id)));
    // Installing a new generation's feeds after the barrier cannot inherit
    // any of those old slots, workflow state or the old command's result.
    assert!(presenter.workflow.snapshot().view.is_none());
    assert!(presenter.container.events.lock().unwrap().iter().all(
        |event| !matches!(event, ContainerSlotEvent::Launched { launch, .. }
            if launch.facts.step.as_deref() == Some("late-old-step"))
    ));
    assert!(submitted.feeds.command_result_rx.try_recv().is_err());
    assert!(!presenter.command_cancel.is_cancelled());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_preserves_launch_identity_metadata_and_reconnect_clear() {
    use crate::data::{
        config::runtime::RuntimeKind,
        launch_metadata::{LaunchFacts, LaunchId},
        program_status::ProgramState,
        session::AgentName,
    };
    let unit = unit(
        "command::instance::remote::contracts::remote_preserves_launch_identity_metadata_and_reconnect_clear",
    );
    let tab_id = TabId::new();
    let make_launch = |name: &str, runtime| {
        LaunchMetadata::new(
            LaunchId::new(),
            LaunchFacts::agent(AgentName::new(name).unwrap(), None)
                .on_runtime(Some(runtime))
                .for_step("review"),
        )
    };
    let backbone = make_launch("custom-leader", RuntimeKind::BuiltinExperimental);
    let leader =
        SlotSnapshot::for_launch(SlotId(uuid::Uuid::new_v4()), backbone.clone(), None, false);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![leader.clone()],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("missing tab")
    };
    let StartupRun::Started(submitted) = tab.startup else {
        panic!("missing startup")
    };
    assert_eq!(submitted.launch, backbone);
    let events = tab.feeds.container.events.clone();
    events.lock().unwrap().clear();
    let mut described = backbone.clone();
    described.facts = LaunchFacts::agent(
        AgentName::new("resolved-leader").unwrap(),
        Some("actual".into()),
    )
    .on_runtime(Some(RuntimeKind::BuiltinExperimental));
    unit.delta(InstanceDelta::SlotLaunchDescribed {
        tab_id: tab_id.clone(),
        slot_id: leader.slot_id,
        launch: described.clone(),
    });
    let unrelated = make_launch("obsolete", RuntimeKind::Docker);
    unit.delta(InstanceDelta::SlotLaunchDescribed {
        tab_id: tab_id.clone(),
        slot_id: leader.slot_id,
        launch: unrelated,
    });
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    assert_eq!(
        queued
            .iter()
            .filter(|e| matches!(e, ContainerSlotEvent::LaunchDescribed { .. }))
            .count(),
        1
    );
    assert!(queued.iter().any(
        |e| matches!(e, ContainerSlotEvent::LaunchDescribed { launch } if launch == &described)
    ));

    let launch = make_launch("custom-reviewer", RuntimeKind::Docker);
    let mut step =
        SlotSnapshot::for_launch(SlotId(uuid::Uuid::new_v4()), launch.clone(), None, false);
    step.placement = Some(crate::data::instance_snapshot::SlotPlacement::Step);
    unit.delta(InstanceDelta::SlotLaunched {
        tab_id: tab_id.clone(),
        slot: step.clone(),
    });
    let status = Some(EffectiveStatus {
        state: ProgramState::Blocked,
        kind: None,
        progress: None,
        msg: None,
        app: None,
        id: None,
    });
    unit.frame(EngineFrame::ProgramStatus {
        tab_id: tab_id.clone(),
        slot_id: step.slot_id,
        status: status.clone(),
    });
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    assert!(queued.iter().any(
        |e| matches!(e, ContainerSlotEvent::Launched { launch: actual, .. } if actual == &launch)
    ));
    assert!(queued.iter().any(|e| matches!(e, ContainerSlotEvent::Reported { launch_id, status: actual, .. } if launch_id == &launch.launch_id && actual == &status)));
    // Reconnect to the same live slot: authoritative clear must reach that
    // same launch, even though no new SlotLaunched delta arrives.
    step.program_status = None;
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id,
        vec![leader, step],
    )]));
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, ContainerSlotEvent::Reported { launch_id, status: None, .. } if launch_id == &launch.launch_id)));
}

fn placed(
    launch: LaunchMetadata,
    placement: crate::data::instance_snapshot::SlotPlacement,
) -> SlotSnapshot {
    let mut slot = SlotSnapshot::for_launch(SlotId(uuid::Uuid::new_v4()), launch, None, false);
    slot.placement = Some(placement);
    slot
}

/// WI 0113 F2: the relay retires an attach's submit-time window without a
/// successor; the viewer queues the same typed removal the local command
/// queues, for its own bound launch, then the target window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retired_backbone_is_removed_by_launch_not_left_blank() {
    use crate::data::instance_snapshot::SlotPlacement;
    use crate::data::launch_metadata::{LaunchFacts, LaunchId};
    let unit = unit(
        "command::instance::remote::contracts::a_retired_backbone_is_removed_by_launch_not_left_blank",
    );
    let tab_id = TabId::new();
    let submitted = placed(
        LaunchMetadata::unknown(LaunchId::new()),
        SlotPlacement::Sequential,
    );
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![submitted.clone()],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let StartupRun::Started(bound) = tab.startup else {
        panic!("missing startup")
    };
    let events = tab.feeds.container.events.clone();
    events.lock().unwrap().clear();
    let target = placed(
        LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step("attach")),
        SlotPlacement::Step,
    );
    unit.delta(InstanceDelta::SlotExited {
        tab_id: tab_id.clone(),
        slot_id: submitted.slot_id,
        exit_code: None,
        final_screen: None,
        retired: true,
    });
    unit.delta(InstanceDelta::SlotLaunched {
        tab_id,
        slot: target.clone(),
    });
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    assert!(
        matches!(&queued[..2], [
            ContainerSlotEvent::SequentialRetired { launch_id },
            ContainerSlotEvent::Launched { launch, .. },
        ] if *launch_id == bound.launch.launch_id && launch.launch_id == target.launch_metadata().launch_id),
        "{:?}",
        queued
            .iter()
            .map(std::mem::discriminant)
            .collect::<Vec<_>>()
    );
}

/// WI 0113 F3: a snapshot whose only live windows are group steps (the
/// sequential slot before the group already exited) binds no second window:
/// the provisional bound one is retired, each step opens once, and after the
/// group the next sequential slot is a launch of its own, not a description
/// of the retired one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_only_snapshot_binds_no_backbone_and_later_launches_its_own() {
    use crate::data::instance_snapshot::SlotPlacement;
    use crate::data::launch_metadata::{LaunchFacts, LaunchId};
    let unit = unit(
        "command::instance::remote::contracts::a_step_only_snapshot_binds_no_backbone_and_later_launches_its_own",
    );
    let tab_id = TabId::new();
    let review = placed(
        LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step("review")),
        SlotPlacement::Step,
    );
    let lint = placed(
        LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step("lint")),
        SlotPlacement::Step,
    );
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![review.clone(), lint.clone()],
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    let StartupRun::Started(bound) = tab.startup else {
        panic!("missing startup")
    };
    assert_ne!(bound.launch.launch_id, review.launch_metadata().launch_id);
    let events = tab.feeds.container.events.clone();
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    assert!(queued.iter().any(|e| matches!(e,
        ContainerSlotEvent::SequentialRetired { launch_id } if *launch_id == bound.launch.launch_id)));
    let launched: Vec<_> = queued
        .iter()
        .filter_map(|e| match e {
            ContainerSlotEvent::Launched { launch, .. } => launch.facts.step.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(launched, ["review", "lint"]);
    assert!(!queued
        .iter()
        .any(|e| matches!(e, ContainerSlotEvent::SequentialLaunched { .. })));

    unit.delta(InstanceDelta::GroupFinished {
        tab_id: tab_id.clone(),
    });
    let next = placed(
        LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step("publish")),
        SlotPlacement::Sequential,
    );
    unit.delta(InstanceDelta::SlotLaunched {
        tab_id,
        slot: next.clone(),
    });
    let queued: Vec<_> = events.lock().unwrap().drain(..).collect();
    assert!(
        queued.iter().any(|e| matches!(e,
            ContainerSlotEvent::SequentialLaunched { launch, .. }
                if launch.launch_id == next.launch_metadata().launch_id)),
        "the next sequential slot gets its own window and I/O"
    );
    assert!(!queued
        .iter()
        .any(|e| matches!(e, ContainerSlotEvent::LaunchDescribed { .. })));
}

/// WI 0113 F6: the presenter names a window by its launch; a step window's
/// wire slot id is a different id. A window request leaves this viewer with
/// the engine's slot id, so the host can resolve and claim that window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_requests_name_the_engine_slot_not_the_launch() {
    use crate::data::frontend_protocol::ContainerWindowStateWire;
    use crate::data::instance_snapshot::SlotPlacement;
    use crate::data::launch_metadata::{LaunchFacts, LaunchId};
    let mut unit = unit(
        "command::instance::remote::contracts::window_requests_name_the_engine_slot_not_the_launch",
    );
    let tab_id = TabId::new();
    let backbone = placed(
        LaunchMetadata::unknown(LaunchId::new()),
        SlotPlacement::Sequential,
    );
    let mut review = placed(
        LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step("review")),
        SlotPlacement::Step,
    );
    review.dormant = false;
    let mut backbone_dormant = backbone.clone();
    backbone_dormant.dormant = true;
    assert_ne!(review.slot_id.0, review.launch_metadata().launch_id.0);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        vec![backbone_dormant, review.clone()],
    )]));
    let InitialTabOpened::Normal { .. } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    unit.sent();
    for (launch, wire) in [
        (review.launch_metadata().launch_id, review.slot_id),
        (backbone.launch_metadata().launch_id, backbone.slot_id),
    ] {
        unit.backend.ui_request(UiRequest::SetContainerWindow {
            tab_id: tab_id.clone(),
            slot_id: SlotId(launch.0),
            state: ContainerWindowStateWire::Maximized,
        });
        let sent = unit.sent();
        assert!(
            sent.iter().any(|frame| matches!(frame,
                FrontendFrame::UiRequest(UiRequest::SetContainerWindow { slot_id, .. })
                    if *slot_id == wire)),
            "{sent:?}"
        );
    }
}

/// Daemon backend: Esc on a parallel step's countdown reaches exactly that
/// step's engine-side flag. The relay publishes each step's countdown; the
/// viewer hands the presenter a per-step flag (what the TUI's Esc sets on the
/// on-screen slot), which leaves as a step-scoped `CancelCountdown`; and the
/// relay raises only that step's engine flag — never a sibling's, never the
/// sequential one. There is no backbone window in this group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn esc_on_a_step_countdown_reaches_only_that_steps_engine_flag() {
    use crate::command::instance::relay::TabRelay;
    use crate::data::frontend_protocol::TabKindWire;
    use crate::data::launch_metadata::{LaunchFacts, LaunchId};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut unit = unit(
        "command::instance::remote::contracts::esc_on_a_step_countdown_reaches_only_that_steps_engine_flag",
    );
    let tab_id = TabId::new();
    let engine_feeds = crate::command::instance::feeds::TabCommandFeeds::new();
    let mut relay = TabRelay::new(
        tab_id.clone(),
        &session_at(&unit.root),
        TabKindWire::Normal,
        engine_feeds.clone(),
        None,
        (100, 30),
    );
    let mut engine_flags = Vec::new();
    engine_feeds
        .container
        .push(ContainerSlotEvent::GroupStarted);
    for (step, secs) in [("build", 7), ("lint", 5)] {
        let launch = LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step(step));
        let launch_id = launch.launch_id;
        let flag = Arc::new(AtomicBool::new(false));
        engine_flags.push(flag.clone());
        for event in [
            ContainerSlotEvent::Launched { launch, io: None },
            ContainerSlotEvent::YoloStarted {
                step_name: step.into(),
                launch_id,
                cancel_flag: flag,
            },
            ContainerSlotEvent::YoloTick {
                step_name: step.into(),
                launch_id,
                remaining_secs: secs,
            },
        ] {
            engine_feeds.container.push(event);
        }
    }
    relay.pump(None);
    unit.welcome(instance_snapshot(vec![tab_snapshot(
        &unit.root,
        tab_id.clone(),
        relay.snapshot().slots,
    )]));
    let InitialTabOpened::Normal { tab } = unit.backend.open_initial(session_spec(&unit.root))
    else {
        panic!("expected the daemon tab");
    };
    unit.sent();
    let presenter_flags: HashMap<String, Arc<AtomicBool>> = tab
        .feeds
        .container
        .events
        .lock()
        .unwrap()
        .drain(..)
        .filter_map(|event| match event {
            ContainerSlotEvent::YoloStarted {
                step_name,
                cancel_flag,
                ..
            } => Some((step_name, cancel_flag)),
            _ => None,
        })
        .collect();
    assert_eq!(presenter_flags.len(), 2, "each step's countdown is its own");

    // Esc on `build`, the agent on screen.
    presenter_flags["build"].store(true, Ordering::SeqCst);
    let cancels: Vec<Option<String>> = unit
        .sent()
        .into_iter()
        .filter_map(|frame| match frame {
            FrontendFrame::CancelCountdown { step_name, .. } => Some(step_name),
            _ => None,
        })
        .collect();
    assert_eq!(cancels, [Some("build".to_string())]);
    for step in &cancels {
        relay.cancel_countdown(step.as_deref(), None);
    }
    assert!(engine_flags[0].load(Ordering::SeqCst), "build's countdown");
    assert!(!engine_flags[1].load(Ordering::SeqCst), "lint is untouched");
    assert!(
        !engine_feeds.yolo_cancel_flag.load(Ordering::SeqCst),
        "the sequential countdown is untouched"
    );
}

#[test]
fn command_result_wire_retains_known_and_unfamiliar_error_codes() {
    use crate::data::frontend_protocol::{CommandResultWire, ErrorWire};
    for (code, exit, status) in [
        ("invalid_flag_value", 2, 400),
        ("invalid_request", 2, 400),
        ("unknown_agent", 4, 404),
        ("native_capability_unavailable", 1, 409),
        ("agent_untrusted", 2, 403),
        ("cancelled", 130, 500),
        ("future_remote_refusal", 2, 500),
    ] {
        let wire = CommandResultWire {
            automation: None,
            exit_code: exit,
            outcome: None,
            error: Some(ErrorWire {
                code: code.into(),
                message: "remote reason".into(),
                details: None,
            }),
        };
        let decoded: CommandResultWire =
            serde_json::from_value(serde_json::to_value(&wire).unwrap()).unwrap();
        let error = result_from_wire(&decoded).unwrap_err();
        assert_eq!(error.code(), code);
        assert_eq!(i32::from(error.exit_code()), exit);
        assert_eq!(error.http_status(), status);
        assert_eq!(error.to_string(), "remote reason");
        let CommandError::Relayed(source) = error else {
            panic!("typed relay required")
        };
        assert_eq!(source.exit_code, wire.exit_code);
    }
}

/// A daemon's refusal of a frontend (a failed instance start) keeps its code
/// and exit class on the client, so a daemon-backed launch with an invalid
/// `--set` exits 2 like a local one; a refusal from an older daemon without
/// an exit class and transport failures stay exit 1.
#[test]
fn a_remote_start_refusal_keeps_its_code_and_exit_class() {
    let refused = RemoteConnectError::Refused {
        code: "invalid_flag_value".into(),
        message: "invalid --set".into(),
        exit_code: Some(2),
    };
    assert_eq!(refused.exit_code(), 2);
    let error = CommandError::from(refused);
    assert_eq!(
        (error.code(), error.exit_code(), error.http_status()),
        ("invalid_flag_value", 2, 400)
    );
    assert_eq!(error.to_string(), "invalid --set");
    let older = RemoteConnectError::Refused {
        code: "primary_exists".into(),
        message: "taken".into(),
        exit_code: None,
    };
    assert_eq!(older.exit_code(), 1);
    assert_eq!(CommandError::from(older).code(), "primary_exists");
    let unreachable = RemoteConnectError::Unreachable("down".into());
    assert_eq!(unreachable.exit_code(), 1);
    assert_eq!(
        CommandError::from(unreachable).code(),
        crate::data::fs::api_db::failure_codes::INTERNAL
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_tab_open_waiters_ignore_another_frontends_tab() {
    let unit = unit(
        "command::instance::remote::contracts::keyed_tab_open_waiters_ignore_another_frontends_tab",
    );
    unit.welcome(instance_snapshot(vec![]));
    let request_id = uuid::Uuid::new_v4();
    let (reply, received) = std::sync::mpsc::channel();
    {
        let mut state = unit.backend.shared.lock();
        state.open_requests_supported = true;
        state.open_waiters.push_back(OpenWaiter {
            request_id,
            request_seq: None,
            reply,
            seed: None,
        });
    }
    let mut foreign = tab_snapshot(&unit.root, TabId::new(), vec![]);
    foreign.open_request_id = Some(uuid::Uuid::new_v4());
    unit.delta(InstanceDelta::TabOpened(foreign));
    assert!(received.try_recv().is_err());
    let mut requested = tab_snapshot(&unit.root, TabId::new(), vec![]);
    requested.open_request_id = Some(request_id);
    unit.delta(InstanceDelta::TabOpened(requested.clone()));
    let opened = received.try_recv().unwrap().unwrap();
    assert_eq!(
        unit.backend.tab_id(&opened.session.id()),
        Some(requested.tab_id)
    );
}
