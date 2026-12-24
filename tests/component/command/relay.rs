//! Production relay contracts retained from the nextgen daemon fixes.
use awman::command::instance::{
    feeds::{ContainerSlotEvent, ContainerSlotIo, TabCommandFeeds},
    relay::{InstanceEvent, TabRelay},
};
use awman::data::{
    frontend_protocol::{TabKindWire, WorkflowRequestWire},
    ids::TabId,
    instance_snapshot::InstanceDelta,
    session::{Session, SessionOpenOptions},
    workflow_state::{WorkflowPhase, WorkflowSummary},
};
use awman::engine::workflow::EngineRequest;

#[test]
fn init_work_items_setup_uses_shared_optional_text_prompts_for_instance_frontends() {
    use awman::command::dispatch::{
        catalogue::{CommandCatalogue, FrontendKind},
        parsed_input,
    };
    use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use awman::data::config::work_items::WorkItemsConfig;
    use awman::data::dialog::{DialogRequest, DialogResponse};
    use awman::engine::{agent_runtime::frontend::AgentIo, init::frontend::InitFrontend};

    for kind in [
        FrontendKind::Tui,
        FrontendKind::RELAYED_TUI,
        FrontendKind::RELAYED_CLI,
        FrontendKind::Daemon {
            feature: awman::data::daemon_state::FeatureName::Engine,
            listener: awman::data::daemon_state::CommandListener::Local,
        },
    ] {
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        response_tx
            .send(DialogResponse::Text("aspec/items".into()))
            .unwrap();
        response_tx
            .send(DialogResponse::Text(String::new()))
            .unwrap();
        let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut frontend = InstanceCommandFrontend::new(
            parsed_input::parse("init", CommandCatalogue::get()).unwrap(),
            DialogChannels::new(request_tx, response_rx),
            AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        )
        .with_kind(kind);
        let result = frontend.ask_work_items_setup().unwrap();
        assert_eq!(
            result,
            Some(WorkItemsConfig {
                dir: Some("aspec/items".into()),
                template: None,
                ..WorkItemsConfig::default()
            }),
            "{kind:?}"
        );
        assert_eq!(
            request_rx.try_iter().collect::<Vec<_>>(),
            vec![
                DialogRequest::TextInput {
                    title: awman::command::prompts::work_items_dir().title,
                    prompt: awman::command::prompts::work_items_dir().body,
                    default_text: None,
                },
                DialogRequest::TextInput {
                    title: awman::command::prompts::work_item_template().title,
                    prompt: awman::command::prompts::work_item_template().body,
                    default_text: None,
                },
            ],
            "{kind:?}"
        );
    }
}

#[test]
fn init_work_items_setup_interrupt_aborts_without_asking_for_a_template() {
    use awman::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
    use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use awman::data::dialog::{DialogRequest, DialogResponse};
    use awman::engine::{agent_runtime::frontend::AgentIo, init::frontend::InitFrontend};

    let (request_tx, request_rx) = std::sync::mpsc::channel();
    let (response_tx, response_rx) = std::sync::mpsc::channel();
    response_tx.send(DialogResponse::Interrupted).unwrap();
    let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut frontend = InstanceCommandFrontend::new(
        parsed_input::parse("init", CommandCatalogue::get()).unwrap(),
        DialogChannels::new(request_tx, response_rx),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        TabCommandFeeds::new(),
    );
    assert!(frontend.ask_work_items_setup().is_err());
    assert_eq!(
        request_rx.try_iter().collect::<Vec<_>>(),
        vec![DialogRequest::TextInput {
            title: awman::command::prompts::work_items_dir().title,
            prompt: awman::command::prompts::work_items_dir().body,
            default_text: None,
        }]
    );
}

/// A relayed CLI that has no input answers the work-item questions from the same headless defaults as the local CLI and
/// sends no dialog.
#[test]
fn init_work_items_setup_uses_cli_headless_defaults_for_a_relayed_cli() {
    use awman::command::dispatch::{
        catalogue::{CommandCatalogue, FrontendKind},
        parsed_input,
    };
    use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use awman::engine::{agent_runtime::frontend::AgentIo, init::frontend::InitFrontend};

    let (request_tx, request_rx) = std::sync::mpsc::channel();
    let (_response_tx, response_rx) = std::sync::mpsc::channel();
    let (stdout, _) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut frontend = InstanceCommandFrontend::new(
        parsed_input::parse("init", CommandCatalogue::get()).unwrap(),
        DialogChannels::new(request_tx, response_rx),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        TabCommandFeeds::new(),
    )
    .with_kind(FrontendKind::RELAYED_CLI)
    .with_input_available(false);
    assert_eq!(
        frontend.ask_work_items_setup().unwrap(),
        awman::command::headless::HeadlessDefaults::cli().work_items_setup()
    );
    assert!(request_rx.try_iter().next().is_none(), "no dialog");
}

#[test]
fn refresh_uses_the_tab_terminal_on_local_and_daemon_tui_backends() {
    use awman::command::dispatch::{
        catalogue::{CommandCatalogue, FrontendKind},
        parsed_input,
    };
    use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use awman::data::{
        config::{runtime::RuntimeKind, LaunchMode},
        launch_metadata::LaunchFacts,
        session::AgentName,
    };
    use awman::engine::{
        agent::AgentImageFrontend,
        agent_runtime::frontend::{AgentIo, AgentStatus},
    };
    for kind in [FrontendKind::Tui, FrontendKind::RELAYED_TUI] {
        for runtime in [
            RuntimeKind::Docker,
            RuntimeKind::AppleContainers,
            RuntimeKind::BuiltinExperimental,
        ] {
            for command in ["ready --refresh", "init", "project setup --audit"] {
                let feeds = TabCommandFeeds::new();
                let events = feeds.container.events.clone();
                let (requests, _requests_rx) = std::sync::mpsc::channel();
                let (_responses, responses_rx) = std::sync::mpsc::channel();
                let (stdout, mut output) = tokio::sync::mpsc::unbounded_channel();
                let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
                let input = stdin_tx.clone();
                let (resize, resize_rx) = tokio::sync::mpsc::unbounded_channel();
                let mut frontend = InstanceCommandFrontend::new(
                    parsed_input::parse(command, CommandCatalogue::get()).unwrap(),
                    DialogChannels::new(requests, responses_rx),
                    AgentIo {
                        stdout: stdout.clone(),
                        stderr: stdout,
                        stdin_tx,
                        stdin_rx,
                        resize: Some(resize_rx),
                        initial_size: Some((103, 37)),
                    },
                    feeds,
                )
                .with_kind(kind);
                let facts = LaunchFacts::agent(AgentName::new("claude").unwrap(), None)
                    .on_runtime(Some(runtime))
                    .via(LaunchMode::Stdio);
                let awman::engine::agent::AuditSession {
                    io: mut agent,
                    mut lifecycle,
                } = frontend.audit_session(facts.clone());
                let mut io = agent.take_io();
                assert_eq!(
                    io.initial_size,
                    Some((103, 37)),
                    "{kind:?} {runtime:?} {command}"
                );
                input.send(b"continue\r".to_vec()).unwrap();
                assert_eq!(io.stdin_rx.try_recv().unwrap(), b"continue\r");
                resize.send((120, 40)).unwrap();
                assert_eq!(io.resize.as_mut().unwrap().try_recv().unwrap(), (120, 40));
                io.stdout.send(b"audit output".to_vec()).unwrap();
                assert_eq!(output.try_recv().unwrap(), b"audit output");
                agent.report_status(AgentStatus::Running {
                    container_name: "refresh".into(),
                });
                lifecycle.finished(7);
                drop(lifecycle);
                let events = events.lock().unwrap();
                assert!(events.iter().any(|e| matches!(e, ContainerSlotEvent::LaunchDescribed { launch } if launch.facts == facts)));
                assert!(events.iter().any(|e| matches!(e, ContainerSlotEvent::SequentialRunning { container_name, .. } if container_name == "refresh")));
                assert!(events.iter().any(|e| matches!(
                    e,
                    ContainerSlotEvent::SequentialExited { exit_code: 7, .. }
                )));
            }
        }
    }
}

#[test]
fn complete_phase_plans_reach_the_overview_and_api_before_steps_start() {
    use awman::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
    use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use awman::data::instance_snapshot::{StepViewStatus, WorkflowStepKind};
    use awman::data::workflow_state::{PhaseKind, PhaseStepState, PhaseStepStatus, WorkflowState};
    use awman::engine::agent_runtime::frontend::AgentIo;
    use awman::engine::workflow::{
        actions::{WorkflowStepProgressInfo, WorkflowStepStatus},
        frontend::WorkflowFrontend,
    };

    let s = crate::support::sandbox(
        "command::relay::complete_phase_plans_reach_the_overview_and_api_before_steps_start",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let feeds = TabCommandFeeds::new();
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        None,
        (80, 24),
    );
    let (requests, _requests_rx) = std::sync::mpsc::channel();
    let (_responses, responses_rx) = std::sync::mpsc::channel();
    let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut frontend = InstanceCommandFrontend::new(
        parsed_input::parse("exec workflow example.toml", CommandCatalogue::get()).unwrap(),
        DialogChannels::new(requests, responses_rx),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        feeds.clone(),
    );
    let mut state = WorkflowState::new("example".into(), &[], "hash".into(), None);
    state.setup_step_states = vec![PhaseStepState {
        description: "run_shell: prepare".into(),
        status: PhaseStepStatus::Succeeded,
    }];
    // Identical descriptions must keep distinct positions and statuses.
    state.teardown_step_states = vec![
        PhaseStepState {
            description: "run_shell: verify".into(),
            status: PhaseStepStatus::Pending,
        };
        3
    ];
    frontend.report_workflow_state(&state);
    let progress = [WorkflowStepProgressInfo {
        name: "implement".into(),
        agent: "claude".into(),
        model: Some("resolved-model".into()),
        has_step_override: true,
        status: WorkflowStepStatus::Succeeded,
        depends_on: vec![],
        max_concurrent: Some(2),
    }];
    frontend.report_workflow_progress(&progress);
    state.current_phase = WorkflowPhase::Teardown;

    for (statuses, expected) in [
        (
            [
                PhaseStepStatus::Pending,
                PhaseStepStatus::Pending,
                PhaseStepStatus::Pending,
            ],
            [
                StepViewStatus::Pending,
                StepViewStatus::Pending,
                StepViewStatus::Pending,
            ],
        ),
        (
            [
                PhaseStepStatus::Running,
                PhaseStepStatus::Pending,
                PhaseStepStatus::Pending,
            ],
            [
                StepViewStatus::Running,
                StepViewStatus::Pending,
                StepViewStatus::Pending,
            ],
        ),
        (
            [
                PhaseStepStatus::Succeeded,
                PhaseStepStatus::Running,
                PhaseStepStatus::Pending,
            ],
            [
                StepViewStatus::Done,
                StepViewStatus::Running,
                StepViewStatus::Pending,
            ],
        ),
        (
            [
                PhaseStepStatus::Succeeded,
                PhaseStepStatus::Failed {
                    error: "failed".into(),
                },
                PhaseStepStatus::Skipped,
            ],
            [
                StepViewStatus::Done,
                StepViewStatus::Error,
                StepViewStatus::Skipped,
            ],
        ),
    ] {
        for (step, status) in state.teardown_step_states.iter_mut().zip(statuses) {
            step.status = status;
        }
        frontend.report_workflow_state(&state);
        if expected[1] == StepViewStatus::Running {
            // The engine persists first, then sends the notification.
            frontend.on_phase_step_started(PhaseKind::Teardown, "run_shell: verify");
        }
        // Main-step progress must not remove pending phase rows.
        frontend.report_workflow_progress(&progress);
        let overview = feeds.workflow.snapshot().view.unwrap();
        assert_eq!(overview.steps.len(), 5);
        assert_eq!(overview.steps[0].kind, WorkflowStepKind::Setup);
        assert_eq!(overview.steps[0].status, StepViewStatus::Done);
        assert_eq!(overview.steps[1].kind, WorkflowStepKind::Agent);
        assert_eq!(overview.steps[1].agent.as_deref(), Some("claude"));
        assert_eq!(overview.steps[1].model.as_deref(), Some("resolved-model"));
        assert_eq!(overview.max_concurrent, Some(2));
        for (step, status) in overview.steps[2..].iter().zip(expected) {
            assert_eq!(step.kind, WorkflowStepKind::Teardown);
            assert_eq!(step.name, "run_shell: verify");
            assert_eq!(step.status, status);
        }
        let updates = relay.pump(Some(&session));
        assert!(updates.iter().any(|event| matches!(event,
            InstanceEvent::Delta(InstanceDelta::Workflow { view: Some(view), .. })
                if view == &overview
        )));
        let api_snapshot = serde_json::to_value(relay.snapshot()).unwrap();
        assert_eq!(
            api_snapshot["workflow"],
            serde_json::to_value(&overview).unwrap()
        );
        let worker_view = awman::command::daemon_api::workflow_view::client_view(
            serde_json::to_value(&state).unwrap(),
        );
        assert_eq!(worker_view["phase"], "teardown");
        assert_eq!(
            worker_view["teardown_step_states"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }
    drop(relay);
    s.finish();
}

#[tokio::test]
async fn attaching_stuck_events_preserves_workflow_requests_and_parallel_backbone() {
    let s = crate::support::sandbox(
        "command::relay::attaching_stuck_events_preserves_workflow_requests_and_parallel_backbone",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let feeds = TabCommandFeeds::new();
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        None,
        (80, 24),
    );
    let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
    let launch_id = feeds.container.launch_id();
    let (_initial_stdout, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, _initial_stdin) = tokio::sync::mpsc::unbounded_channel();
    let (resize_tx, _initial_resize) = tokio::sync::mpsc::unbounded_channel();
    feeds
        .container
        .push(ContainerSlotEvent::SequentialLaunched {
            launch: awman::data::launch_metadata::LaunchMetadata::new(
                launch_id,
                awman::data::launch_metadata::LaunchFacts::phase("initial step"),
            ),
            io: ContainerSlotIo {
                claim_tx: None,
                stdout_rx: stdout_rx.into(),
                stdin_tx,
                resize_tx,
            },
        });
    feeds.container.push(ContainerSlotEvent::EngineAttached {
        launch_id,
        requests: Some(requests),
        stuck: None,
    });
    relay.pump(Some(&session));
    let (stuck, rx) = tokio::sync::broadcast::channel(8);
    feeds.container.push(ContainerSlotEvent::EngineAttached {
        launch_id,
        requests: None,
        stuck: Some(rx),
    });
    relay.pump(Some(&session));
    let request = WorkflowRequestWire::OpenControlBoard {
        launch_id: Some(launch_id),
        step_name: "build".into(),
    };
    assert!(relay.request_workflow(request.clone()));
    assert!(
        relay.request_workflow(request),
        "the second viewer joins the same request"
    );
    assert!(
        matches!(received.try_recv(), Ok(EngineRequest::OpenControlBoard {step_name, launch_id: Some(id)}) if step_name == "build" && id == launch_id)
    );
    assert!(
        received.try_recv().is_err(),
        "only one board request reaches the producer"
    );
    assert!(
        !relay.request_workflow(WorkflowRequestWire::OpenControlBoard {
            launch_id: Some(awman::data::launch_metadata::LaunchId::new()),
            step_name: "build".into(),
        })
    );
    feeds.container.push(ContainerSlotEvent::GroupStarted);
    relay.pump(Some(&session));
    let (_stdout, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, _stdin) = tokio::sync::mpsc::unbounded_channel();
    let (resize_tx, _resize) = tokio::sync::mpsc::unbounded_channel();
    feeds
        .container
        .push(ContainerSlotEvent::SequentialLaunched {
            launch: awman::data::launch_metadata::LaunchMetadata::new(
                awman::data::launch_metadata::LaunchId::new(),
                awman::data::launch_metadata::LaunchFacts::phase("next step"),
            ),
            io: ContainerSlotIo {
                claim_tx: None,
                stdout_rx: stdout_rx.into(),
                stdin_tx,
                resize_tx,
            },
        });
    relay.pump(Some(&session));
    let snapshot = relay.snapshot();
    let backbone = snapshot
        .slots
        .iter()
        .find(|slot| slot.step_name == "next step")
        .unwrap();
    assert!(
        backbone.dormant,
        "parallel steps still own the visible slots"
    );
    drop(stuck);
    drop(relay);
    s.finish();
}

/// The daemon relay's half of Ctrl-W after a dynamic run's end board was
/// dismissed. The leader's request channel is attached first; the generated
/// workflow's engine attaches its own only after the leader's window closed.
/// Ctrl-W must reach the engine, never the leader's unread channel, including
/// once the last step's window has closed too.
#[tokio::test]
async fn workflow_requests_reach_an_engine_attached_after_its_launch_window_closed() {
    use awman::data::launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata};
    use awman::engine::workflow::frontend::EngineHandles;
    let s = crate::support::sandbox(
        "command::relay::workflow_requests_reach_an_engine_attached_after_its_launch_window_closed",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut feeds = TabCommandFeeds::new();
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        None,
        (80, 24),
    );
    let launch = |feeds: &mut TabCommandFeeds, title: &str| {
        let (_stdout, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, _stdin) = tokio::sync::mpsc::unbounded_channel();
        let (resize_tx, _resize) = tokio::sync::mpsc::unbounded_channel();
        feeds.container.launch(
            LaunchMetadata::new(LaunchId::new(), LaunchFacts::phase(title)),
            ContainerSlotIo {
                claim_tx: None,
                stdout_rx: stdout_rx.into(),
                stdin_tx,
                resize_tx,
            },
        );
    };

    // The dynamic leader: its own request channel, then its container.
    let (leader_tx, mut leader_rx) = tokio::sync::mpsc::unbounded_channel();
    feeds
        .container
        .attach_engine(EngineHandles::requests(leader_tx));
    launch(&mut feeds, "leader");
    relay.pump(Some(&session));
    feeds.container.exited(0);
    relay.pump(Some(&session));

    // The generated workflow's engine attaches under the closed leader launch.
    let (engine_tx, mut engine_rx) = tokio::sync::mpsc::unbounded_channel();
    feeds
        .container
        .attach_engine(EngineHandles::requests(engine_tx));
    relay.pump(Some(&session));

    // The final step runs and exits; its end board is dismissed.
    launch(&mut feeds, "final step");
    relay.pump(Some(&session));
    feeds.container.exited(0);
    relay.pump(Some(&session));
    assert!(
        relay.snapshot().slots.is_empty(),
        "no window is left to scope the request to"
    );

    relay.request_workflow(WorkflowRequestWire::OpenControlBoard {
        launch_id: None,
        step_name: "final step".into(),
    });
    assert!(matches!(
        engine_rx.try_recv(),
        Ok(EngineRequest::OpenControlBoard { step_name, launch_id: None }) if step_name == "final step"
    ));
    assert!(
        leader_rx.try_recv().is_err(),
        "Ctrl-W went to the finished leader"
    );
    drop(relay);
    s.finish();
}

#[test]
fn workflow_snapshot_matches_published_deltas_and_clears_on_submit() {
    use awman::data::instance_snapshot::YoloState;
    let s = crate::support::sandbox(
        "command::relay::workflow_snapshot_matches_published_deltas_and_clears_on_submit",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let feeds = TabCommandFeeds::new();
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        None,
        (80, 24),
    );
    let invocation = uuid::Uuid::new_v4();
    let path = s.work().join("context");
    feeds
        .workflow
        .publish_remote(invocation, Default::default());
    feeds.workflow.set_context_path(Some(path.clone()));
    *feeds.yolo_state.lock().unwrap() = Some(YoloState {
        generation: 1,
        step_name: "build".into(),
        remaining_secs: 10,
        kind: Default::default(),
    });
    assert!(relay.snapshot().workflow.is_none());
    assert!(relay.snapshot().yolo.is_none());
    let events = relay.pump(Some(&session));
    let snapshot = relay.snapshot();
    assert_eq!(snapshot.workflow_invocation_id, Some(invocation));
    assert_eq!(snapshot.context_path.as_ref(), Some(&path));
    assert!(events.iter().any(|event| matches!(event,
        InstanceEvent::Delta(InstanceDelta::Workflow { view, invocation_id, context_path, .. })
        if view == &snapshot.workflow && invocation_id == &snapshot.workflow_invocation_id && context_path == &snapshot.context_path
    )));
    assert!(events.iter().any(|event| matches!(event,
        InstanceEvent::Delta(InstanceDelta::Yolo { state, .. }) if state == &snapshot.yolo
    )));
    let replacement = s.work().join("replacement");
    feeds.workflow.set_context_path(Some(replacement.clone()));
    assert_eq!(relay.snapshot().context_path.as_ref(), Some(&path));
    let events = relay.pump(Some(&session));
    assert_eq!(relay.snapshot().context_path.as_ref(), Some(&replacement));
    assert!(events.iter().any(|event| matches!(event,
        InstanceEvent::Delta(InstanceDelta::Workflow { context_path: Some(path), .. }) if path == &replacement
    )));
    let (_, events) = relay.reset_for_submit();
    let snapshot = relay.snapshot();
    assert!(
        snapshot.workflow.is_none()
            && snapshot.workflow_invocation_id.is_none()
            && snapshot.context_path.is_none()
    );
    assert!(snapshot.yolo.is_none());
    assert!(events.iter().any(|event| matches!(
        event,
        InstanceEvent::Delta(InstanceDelta::Workflow {
            view: None,
            invocation_id: None,
            context_path: None,
            ..
        })
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        InstanceEvent::Delta(InstanceDelta::Yolo { state: None, .. })
    )));
    drop(relay);
    s.finish();
}

#[test]
fn workflow_progress_is_relayed_even_when_the_phase_does_not_change() {
    let s = crate::support::sandbox(
        "command::relay::workflow_progress_is_relayed_even_when_the_phase_does_not_change",
    );
    let mut session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        TabCommandFeeds::new(),
        None,
        (80, 24),
    );
    let mut summary = WorkflowSummary {
        invocation_id: uuid::Uuid::new_v4(),
        workflow_name: "build".into(),
        work_item: None,
        phase: WorkflowPhase::Main,
        total_steps: 2,
        completed_steps: 0,
        failed_steps: 0,
        current_step: Some("compile".into()),
        updated_at: awman_time::Utc::now(),
    };
    for (step, completed) in [("compile", 0), ("test", 1)] {
        summary.current_step = Some(step.into());
        summary.completed_steps = completed;
        session.state_mut().current_workflow = Some(summary.clone());
        let events = relay.pump(Some(&session));
        assert!(events.iter().any(|event| matches!(event, InstanceEvent::Delta(InstanceDelta::Phase {
            current_workflow: Some(workflow), .. }) if workflow.current_step.as_deref() == Some(step) && workflow.completed_steps == completed)));
    }
    drop(relay);
    s.finish();
}

#[tokio::test]
async fn launch_metadata_and_status_are_forwarded_without_inheritance_or_late_updates() {
    use awman::data::{
        config::{agents::LaunchMode, runtime::RuntimeKind},
        launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata},
        program_status::{EffectiveStatus, ProgramState},
        session::AgentName,
    };
    use awman::engine::terminal_hub::{TerminalHub, TerminalHubConfig};
    let s = crate::support::sandbox("command::relay::launch_metadata_and_status_are_forwarded_without_inheritance_or_late_updates");
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let feeds = TabCommandFeeds::new();
    let hub = std::sync::Arc::new(TerminalHub::new(TerminalHubConfig::default()));
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        Some(hub.clone()),
        (80, 24),
    );
    let io = || {
        let (_tx, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (resize_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        ContainerSlotIo {
            claim_tx: None,
            stdout_rx: stdout_rx.into(),
            stdin_tx,
            resize_tx,
        }
    };
    let id = LaunchId::new();
    feeds
        .container
        .push(ContainerSlotEvent::SequentialLaunched {
            launch: LaunchMetadata::unknown(id),
            io: io(),
        });
    relay.pump(Some(&session));
    let launch = LaunchMetadata::new(
        id,
        LaunchFacts::agent(
            AgentName::new("custom-reviewer").unwrap(),
            Some("resolved".into()),
        )
        .on_runtime(Some(RuntimeKind::BuiltinExperimental))
        .via(LaunchMode::Acp),
    );
    feeds.container.push(ContainerSlotEvent::LaunchDescribed {
        launch: launch.clone(),
    });
    let events = relay.pump(Some(&session));
    assert!(events.iter().any(|e| matches!(e, InstanceEvent::Delta(InstanceDelta::SlotLaunchDescribed { launch: forwarded, .. }) if forwarded == &launch)));
    let snapshot = relay.snapshot();
    assert_eq!(snapshot.slots[0].launch_metadata(), launch);
    let record = hub
        .get(snapshot.slots[0].terminal_id.as_ref().unwrap())
        .unwrap();
    assert_eq!(record.launch_facts().subject, launch.facts.subject);
    assert_eq!(record.runtime, launch.facts.runtime);

    feeds.container.push(ContainerSlotEvent::GroupStarted);
    let old = LaunchMetadata::new(
        LaunchId::new(),
        LaunchFacts::agent(AgentName::new("claude").unwrap(), None)
            .on_runtime(Some(RuntimeKind::BuiltinExperimental))
            .for_step("review"),
    );
    let new = LaunchMetadata::new(
        LaunchId::new(),
        LaunchFacts::agent(AgentName::new("custom-reviewer").unwrap(), None)
            .on_runtime(Some(RuntimeKind::Docker))
            .for_step("review"),
    );
    for launch in [old.clone(), new.clone()] {
        feeds
            .container
            .push(ContainerSlotEvent::Launched { launch, io: None });
    }
    let status = Some(EffectiveStatus {
        state: ProgramState::Blocked,
        kind: None,
        progress: None,
        msg: None,
        app: None,
        id: None,
    });
    feeds.container.push(ContainerSlotEvent::Reported {
        step_name: "review".into(),
        launch_id: new.launch_id,
        status: status.clone(),
    });
    for event in [
        ContainerSlotEvent::Reported {
            step_name: "review".into(),
            launch_id: old.launch_id,
            status: None,
        },
        ContainerSlotEvent::ContainerName {
            step_name: "review".into(),
            launch_id: old.launch_id,
            container_name: "obsolete".into(),
        },
        ContainerSlotEvent::AttachedExited {
            step_name: "review".into(),
            launch_id: old.launch_id,
        },
    ] {
        feeds.container.push(event);
    }
    relay.pump(Some(&session));
    let snapshot = relay.snapshot();
    let slot = snapshot.slots.iter().find(|s| !s.dormant).unwrap();
    assert_eq!(slot.launch_metadata(), new);
    assert_eq!(slot.program_status, status);
    assert!(slot.container_name.is_empty());
    feeds.container.push(ContainerSlotEvent::Reported {
        step_name: "review".into(),
        launch_id: new.launch_id,
        status: None,
    });
    relay.pump(Some(&session));
    assert!(relay
        .snapshot()
        .slots
        .iter()
        .all(|s| s.program_status.is_none()));
    drop(relay);
    s.finish();
}

/// WI 0113 F5: a daemon-hosted setup/teardown window's terminal record keeps
/// the phase title (and transport) its launch published, so an ordinary
/// attach to that terminal names the step, not a generic agent — both for a
/// window opened with its facts and for one described after it opened.
#[tokio::test]
async fn terminal_records_keep_published_phase_titles_for_attach() {
    use awman::command::commands::attach::AttachSlot;
    use awman::data::{
        config::{agents::LaunchMode, runtime::RuntimeKind},
        launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata, LaunchSubject},
        workflow_state::PhaseKind,
    };
    use awman::engine::terminal_hub::{TerminalHub, TerminalHubConfig};
    let s = crate::support::sandbox(
        "command::relay::terminal_records_keep_published_phase_titles_for_attach",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let feeds = TabCommandFeeds::new();
    let hub = std::sync::Arc::new(TerminalHub::new(TerminalHubConfig::default()));
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        Some(hub.clone()),
        (80, 24),
    );
    let io = || {
        let (_tx, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (resize_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        ContainerSlotIo {
            claim_tx: None,
            stdout_rx: stdout_rx.into(),
            stdin_tx,
            resize_tx,
        }
    };
    let attached = |relay: &TabRelay| {
        let snapshot = relay.snapshot();
        let terminal = snapshot.slots[0].terminal_id.clone().unwrap();
        AttachSlot::from_record("attach".into(), &hub.get(&terminal).unwrap()).launch
    };

    // Opened with its facts.
    let setup = LaunchFacts::phase_step(PhaseKind::Setup, "run_shell: install")
        .on_runtime(Some(RuntimeKind::BuiltinExperimental));
    feeds
        .container
        .push(ContainerSlotEvent::SequentialLaunched {
            launch: LaunchMetadata::new(LaunchId::new(), setup.clone()),
            io: io(),
        });
    relay.pump(Some(&session));
    let facts = attached(&relay);
    assert_eq!(
        facts.subject,
        LaunchSubject::Phase {
            title: "[setup] run_shell: install".into()
        }
    );
    assert_eq!(facts.runtime, Some(RuntimeKind::BuiltinExperimental));

    // Opened unknown, then described.
    let id = LaunchId::new();
    feeds
        .container
        .push(ContainerSlotEvent::SequentialLaunched {
            launch: LaunchMetadata::unknown(id),
            io: io(),
        });
    relay.pump(Some(&session));
    assert_eq!(attached(&relay).subject, LaunchSubject::Unknown);
    let teardown = LaunchFacts::phase_step(PhaseKind::Teardown, "run_shell: verify")
        .on_runtime(Some(RuntimeKind::Docker))
        .via(LaunchMode::Acp);
    feeds.container.push(ContainerSlotEvent::LaunchDescribed {
        launch: LaunchMetadata::new(id, teardown.clone()),
    });
    relay.pump(Some(&session));
    let facts = attached(&relay);
    assert_eq!(facts.subject, teardown.subject);
    assert_eq!(facts.transport, Some(LaunchMode::Acp));
    drop(relay);
    s.finish();
}
