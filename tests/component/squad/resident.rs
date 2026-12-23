//! Resident command lifecycle on the production instance host.
use awman::command::{
    dispatch::{catalogue::CommandCatalogue, Engines},
    instance::{
        frontend::PlainPresentation,
        host::{EngineInstanceHost, HostParts, StartupOpener},
        squad_tab_set::SquadTabSet,
    },
    integrations::IntegrationRegistry,
};
use awman::data::{config::env::EnvSnapshot, fs::TaskStore};
use awman::engine::terminal_hub::{TerminalHub, TerminalHubConfig};
use std::sync::Arc;

pub(crate) fn start(
    engines: Engines,
    env: EnvSnapshot,
    store: Arc<TaskStore>,
) -> (Arc<EngineInstanceHost>, Arc<SquadTabSet>) {
    let host = EngineInstanceHost::new(HostParts {
        hub: Arc::new(TerminalHub::new(TerminalHubConfig::default())),
        catalogue: CommandCatalogue::get(),
        registry: IntegrationRegistry::compiled_in(),
        opener: StartupOpener::new(Arc::new(PlainPresentation)),
        executor: None,
        build: "test".into(),
    });
    let tabs = SquadTabSet::start(
        host.clone(),
        engines,
        env,
        Arc::new(PlainPresentation),
        store,
    )
    .unwrap();
    (host, tabs)
}

/// Close the fixture's database after the stopped resident's last pump has
/// released its dashboard. Windows cannot remove an open SQLite database.
pub(crate) fn close_store(store: Arc<TaskStore>) {
    awman_test_support::wait_for_with(
        "resident task store release",
        std::time::Duration::from_secs(5),
        || (Arc::strong_count(&store) == 1).then_some(()),
        || format!("task store owners: {}", Arc::strong_count(&store)),
    );
    drop(store);
}

use awman::{
    command::{
        commands::{
            mount_scope::MountScopeDecision,
            squad::{
                evaluation::{SquadRunFrontends, SquadRunStart},
                gateway::TaskGateway,
            },
        },
        headless::HeadlessDefaults,
        interaction::InteractionDecision,
    },
    data::{
        config::daemon::Interaction,
        frontend_protocol::*,
        ids::{RunId, TaskId},
        instance_snapshot::{InstanceDelta, RunEndWire},
        session::Session,
        workflow_state::WorkflowState,
    },
    engine::{
        agent_runtime::frontend::AgentStatus,
        daemon::features::engine::{EngineHost, EngineStopReason},
        workflow::actions::{AvailableActions, NextAction},
    },
};
use std::time::{Duration, Instant};

pub(crate) fn hello() -> Hello {
    serde_json::from_value(serde_json::json!({"protocol":FRONTEND_SUBPROTOCOL,"build":"test","kind":"tui","role":"secondary",
        "annotations":{},"term_size":{"cols":110,"rows":35},"view":"all","resume":null})).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_authorized_close_cancels_the_pinned_command() {
    let s = crate::support::sandbox(
        "squad::resident::only_an_authorized_close_cancels_the_pinned_command",
    );
    let api = crate::daemon::support::Api::with_config(
        &s,
        serde_json::json!({"daemon":{"features":{"squad":{"enabled":false}}}}),
    )
    .await;
    let env = crate::support::env_snapshot(&s);
    let runtime = &api.api.runtime;
    let host = runtime.engine_host();
    let set = SquadTabSet::start(
        host.clone(),
        runtime.engines().clone(),
        env.clone(),
        Arc::new(PlainPresentation),
        runtime.core().task_store().clone(),
    )
    .unwrap();
    let id = set.id();
    let task = TaskId::new();
    let open = || SquadRunStart {
        task: task.clone(),
        task_name: "daily".into(),
        run_id: RunId::new(),
        session: Session::open_squad_root(&env).unwrap(),
        run_log_dir: s.work().to_owned(),
        preset: HeadlessDefaults::captured(MountScopeDecision::MountCurrentDirOnly),
        cancel: Default::default(),
        interaction: InteractionDecision {
            interaction: Interaction::Interactive,
            pty_size: Some((125, 42)),
        },
    };
    let run = open();
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    let viewer = host.attach_frontend(id.clone(), hello(), tx).await.unwrap();
    let mut frontend = set.run_frontend(&run).unwrap();
    assert!(!frontend.supports_interactive_recovery() && !frontend.can_ask_prerequisites());
    assert_eq!(
        frontend.ask_mount_scope(s.root(), &s.work()).unwrap(),
        MountScopeDecision::MountCurrentDirOnly
    );
    assert!(!frontend
        .confirm_worktree_cleanup("branch", &s.work())
        .unwrap());
    let state = WorkflowState::new("test".into(), &[], "hash".into(), None);
    let actions = AvailableActions {
        can_finish_workflow: true,
        ..Default::default()
    };
    assert_eq!(
        frontend
            .show_workflow_control_board(&state, &actions)
            .unwrap(),
        NextAction::FinishWorkflow
    );
    frontend.report_status(AgentStatus::Running {
        container_name: "leader".into(),
    });
    let mut io = frontend.take_io();
    assert_eq!(io.initial_size, Some((125, 42)));
    assert!(io.resize.is_some());
    io.stdout.send(b"shared output".to_vec()).unwrap();
    frontend.report_workflow_state(&state);
    frontend.yolo_countdown_started("leader", Default::default());
    frontend
        .yolo_countdown_tick("leader", Duration::from_secs(8), Duration::from_secs(10))
        .unwrap();
    host.pump_at(Instant::now());
    let snapshot = host.snapshot(id).unwrap();
    let tab = &snapshot.tabs[1];
    assert_eq!(tab.label.text, "daily");
    let pin = snapshot.squad.as_ref().unwrap().runs[0].pin();
    assert_eq!(
        runtime.squad().gateway.run_tab(&pin).await.unwrap(),
        Some((id.clone(), tab.tab_id.clone()))
    );
    assert!(tab.workflow.is_some());
    assert_eq!(tab.yolo.as_ref().unwrap().remaining_secs, 8);
    assert!(snapshot.pending_dialogs.is_empty());
    let terminal = tab.slots[0].terminal_id.as_ref().unwrap();
    let hub = runtime.core().terminal_hub();
    let owner = awman::data::terminal::TerminalOwner::Run(run.run_id.clone());
    assert_eq!(hub.list(Some(&owner)).len(), 1);
    assert_eq!(&hub.list(Some(&owner))[0].id, terminal);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !hub.snapshot(terminal).unwrap().has_output {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(s.work().join("leader.log")).unwrap(),
        b"shared output"
    );
    // Two local viewers share the one PTY and transfer its existing grant.
    use awman::data::terminal::{TerminalClientFrame as T, TerminalFrame, ViewerIdentity};
    let mut first = api
        .api
        .terminals
        .open(terminal, ViewerIdentity::local())
        .unwrap();
    let mut second = api
        .api
        .terminals
        .open(terminal, ViewerIdentity::local())
        .unwrap();
    for viewer in [&mut first, &mut second] {
        assert!(matches!(
            viewer.next_frame().await,
            Some(TerminalFrame::Snapshot { .. })
        ));
        assert!(matches!(
            viewer.next_frame().await,
            Some(TerminalFrame::ControlState {
                holder: None,
                yours: false
            })
        ));
    }
    assert!(!first.holds_grant() && !second.holds_grant());
    first.handle_client_frame(T::TakeControl).unwrap();
    assert!(matches!(
        first.next_frame().await,
        Some(TerminalFrame::ControlState {
            holder: Some(_),
            yours: true
        })
    ));
    assert!(matches!(
        second.next_frame().await,
        Some(TerminalFrame::ControlState {
            holder: Some(_),
            yours: false
        })
    ));
    first
        .handle_client_frame(T::Input {
            bytes: b"first".to_vec(),
        })
        .unwrap();
    first
        .handle_client_frame(T::Resize {
            cols: 101,
            rows: 31,
        })
        .unwrap();
    second.handle_client_frame(T::TakeControl).unwrap();
    assert!(!first.holds_grant() && second.holds_grant());
    let mut read_only = ViewerIdentity::local();
    read_only.read_only = true;
    let mut read_only = api.api.terminals.open(terminal, read_only).unwrap();
    assert!(read_only.handle_client_frame(T::TakeControl).is_err());
    assert!(second.holds_grant());
    drop(read_only);
    assert!(first
        .handle_client_frame(T::Input {
            bytes: b"stale".to_vec()
        })
        .is_err());
    second
        .handle_client_frame(T::Input {
            bytes: b"second".to_vec(),
        })
        .unwrap();
    second
        .handle_client_frame(T::Resize {
            cols: 109,
            rows: 37,
        })
        .unwrap();
    for expected in [b"first".as_slice(), b"second".as_slice()] {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), io.stdin_rx.recv())
                .await
                .unwrap()
                .unwrap(),
            expected
        );
    }
    assert_eq!(hub.get(terminal).unwrap().cols, 109);
    drop(second);
    assert_eq!(hub.get(terminal).unwrap().cols, 109);
    first.handle_client_frame(T::TakeControl).unwrap();
    assert!(first.holds_grant());
    drop(first);

    // Both frontends dismiss the same countdown, and a late Esc from that
    // generation cannot dismiss the next countdown.
    let (tx, _second_rx) = tokio::sync::mpsc::channel(128);
    let other = host.attach_frontend(id.clone(), hello(), tx).await.unwrap();
    let cancel = FrontendFrame::CancelCountdown {
        tab_id: tab.tab_id.clone(),
        step_name: None,
        generation: Some(tab.yolo.as_ref().unwrap().generation),
    };
    let (a, b) = tokio::join!(
        viewer.handle(2, cancel.clone()),
        other.handle(2, cancel.clone())
    );
    a.unwrap();
    b.unwrap();
    use awman::engine::workflow::actions::YoloTickOutcome;
    assert!(matches!(
        frontend
            .yolo_countdown_tick("leader", Duration::from_secs(7), Duration::from_secs(10))
            .unwrap(),
        YoloTickOutcome::Cancel
    ));
    frontend.yolo_countdown_started("leader", Default::default());
    frontend
        .yolo_countdown_tick("leader", Duration::from_secs(8), Duration::from_secs(10))
        .unwrap();
    other.handle(3, cancel).await.unwrap();
    assert!(matches!(
        frontend
            .yolo_countdown_tick("leader", Duration::from_secs(8), Duration::from_secs(10))
            .unwrap(),
        YoloTickOutcome::Continue
    ));
    host.pump_at(Instant::now());
    let refreshed = host.snapshot(id).unwrap();
    let tab = &refreshed.tabs[1];
    other.disconnected();

    viewer.handle(3, FrontendFrame::Quit).await.unwrap();
    let mut opened = false;
    while let Ok(frame) = rx.try_recv() {
        if let EngineFrame::Delta(InstanceDelta::TabOpened(t)) = frame {
            opened |= t.tab_id == tab.tab_id;
        }
    }
    assert!(opened);
    viewer.disconnected();
    host.drain(EngineStopReason::IdleTimeout).await;
    host.pump_at(Instant::now() + Duration::from_secs(60));
    assert!(!run.cancel.is_cancelled());
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let mut read = hello();
    read.view = Some(ViewScope::Tab(tab.tab_id.clone()));
    read.access = FrontendAccess::ReadOnly;
    let reader = host.attach_frontend(id.clone(), read, tx).await.unwrap();
    assert!(matches!(rx.recv().await, Some(EngineFrame::Welcome { .. })));
    let Some(EngineFrame::Snapshot(restored)) = rx.recv().await else {
        panic!("missing snapshot")
    };
    assert_eq!(restored.tabs.len(), 1);
    assert_eq!(restored.tabs[0].slots, tab.slots);
    assert_eq!(restored.tabs[0].yolo, tab.yolo);
    let close = FrontendFrame::CloseTab {
        tab_id: tab.tab_id.clone(),
    };
    reader.handle(2, close.clone()).await.unwrap();
    assert!(
        matches!(rx.recv().await,Some(EngineFrame::Notice{text,..}) if text.contains("control_read_only"))
    );
    assert!(!run.cancel.is_cancelled());
    let (tx, _rx) = tokio::sync::mpsc::channel(64);
    let writer = host.attach_frontend(id.clone(), hello(), tx).await.unwrap();
    // A requested board has a real dialog identity even though automatic
    // boards use the captured answer. A joining viewer sees the same one.
    let guard = run.cancel.clone().drop_guard();
    let board = tokio::task::spawn_blocking(move || {
        frontend.show_workflow_control_board(
            &state,
            &AvailableActions {
                requested_by_user: true,
                ..actions
            },
        )
    });
    let dialog =
        awman_test_support::wait_for("the requested board", Duration::from_secs(3), || {
            host.snapshot(id).unwrap().pending_dialogs.pop()
        });
    assert_eq!(dialog.tab_id, tab.tab_id);
    let (tx, mut join) = tokio::sync::mpsc::channel(64);
    let joined = host.attach_frontend(id.clone(), hello(), tx).await.unwrap();
    assert!(matches!(
        join.recv().await,
        Some(EngineFrame::Welcome { .. })
    ));
    let Some(EngineFrame::Snapshot(snapshot)) = join.recv().await else {
        panic!("missing board snapshot")
    };
    assert_eq!(snapshot.pending_dialogs[0].dialog_id, dialog.dialog_id);
    let answer = FrontendFrame::DialogResponse {
        dialog_id: dialog.dialog_id,
        response: awman::data::dialog::DialogResponse::Workflow(
            awman::data::dialog::WorkflowChoice::FinishWorkflow,
        ),
    };
    let (a, b) = tokio::join!(joined.handle(2, answer.clone()), writer.handle(2, answer));
    a.unwrap();
    b.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), board)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        NextAction::FinishWorkflow
    );
    guard.disarm();
    assert!(!run.cancel.is_cancelled());
    assert!(host.snapshot(id).unwrap().pending_dialogs.is_empty());
    let (a, b) = tokio::join!(writer.handle(3, close.clone()), joined.handle(3, close));
    a.unwrap();
    b.unwrap();
    assert!(run.cancel.is_cancelled());
    assert!(host.tab(id, &tab.tab_id).is_none());
    let next = open();
    let mut next_frontend = set.run_frontend(&next).unwrap();
    for n in 0..600 {
        next_frontend.write_message(awman::data::message::UserMessage {
            level: awman::data::message::MessageLevel::Info,
            text: format!("line {n}"),
        });
    }
    host.pump_at(Instant::now());
    set.run_finished(
        &run.run_id,
        RunEndWire::Cancelled,
        Err(awman::command::error::CommandError::Aborted),
    );
    let second = host.snapshot(id).unwrap();
    let log = &second.tabs[1].status_log;
    assert!(log.len() < 600);
    assert!(log.first().unwrap().text.contains("truncated"));
    assert_eq!(log.last().unwrap().text, "line 599");
    assert_ne!(tab.tab_id, second.tabs[1].tab_id);
    assert!(second.tabs[1].closing.is_none());
    assert!(runtime
        .squad()
        .gateway
        .run_tab(&pin)
        .await
        .unwrap()
        .is_none());
    assert!(!next.cancel.is_cancelled());
    set.run_finished(
        &next.run_id,
        RunEndWire::Failed,
        Err(awman::command::error::CommandError::Other(
            "leader failed".into(),
        )),
    );
    assert_eq!(
        host.tab(id, &second.tabs[1].tab_id)
            .unwrap()
            .closing
            .unwrap()
            .reason,
        RunEndWire::Failed
    );
    host.pump_at(Instant::now() + Duration::from_secs(31));
    assert_eq!(host.snapshot(id).unwrap().tabs.len(), 1);
    assert!(!next.cancel.is_cancelled());
    let third = open();
    let _third_frontend = set.run_frontend(&third).unwrap();
    set.stop();
    assert!(third.cancel.is_cancelled());
    api.shutdown().await;
    s.finish();
}
