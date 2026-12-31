//! A builtin-backend TUI shows the Squad pseudo-project from a real private
//! daemon (WI 0180): the production connector discovers the resident Squad
//! tab set through the daemon's task API, connects a secondary frontend that
//! presents every engine tab, and the dashboard refuses to close. The TUI's
//! own instance stays local. No host agent runs.
use std::sync::Arc;
use std::time::Duration;

use awman::command::dispatch::{catalogue::CommandCatalogue, Engines};
use awman::command::instance::backend::BackendKind as InstanceKind;
use awman::command::instance::local::LocalInstanceBackend;
use awman::command::instance::InstanceParts;
use awman::data::instance_snapshot::SquadEntryStatus;
use awman::data::session::{Session, SessionOpenOptions};
use awman::data::session_manager::SessionManager;
use awman::frontend::tui::app::App;
use awman::frontend::tui::command_frontend::TuiPresentation;
use awman::frontend::tui::tabs::{Tab, TabHost};
use awman::frontend::tui::DaemonSquadConnector;

use crate::support::{
    self,
    backend::{Backend, BackendKind},
};

const DASHBOARD_REFUSAL: &str = "The Squad dashboard cannot be closed.";

fn tick_until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
    let probe = std::cell::RefCell::new(app);
    awman_test_support::wait_for_with(
        what,
        Duration::from_secs(30),
        || {
            let mut app = probe.borrow_mut();
            app.tick_all_tabs();
            app.poll_dialog_requests();
            done(&app).then_some(())
        },
        || {
            let app = probe.borrow();
            format!(
                "status {:?}, bar {:?}",
                app.squad.status, app.status_bar.text
            )
        },
    );
}

/// Drop `app` and wait until its tabs' git polls have ended. A poll runs git in
/// the tab's directory and is only aborted between two reads, so git can
/// outlive the tab. Windows can't remove a directory a process runs in. Each
/// poll holds its tab's summary until it has ended.
fn close(app: App) {
    let polls: Vec<_> = app
        .tabs
        .iter()
        .map(|tab| Arc::downgrade(&tab.git_diff_summary))
        .collect();
    drop(app);
    awman_test_support::wait_for(
        "the closed tabs' git polls to end",
        Duration::from_secs(30),
        || {
            polls
                .iter()
                .all(|poll| poll.strong_count() == 0)
                .then_some(())
        },
    );
}

fn keys(app: &mut App, text: &str) {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    for ch in text.chars() {
        let code = match ch {
            '\n' => KeyCode::Enter,
            '\t' => KeyCode::Down,
            '\u{1b}' => KeyCode::Esc,
            '\u{8}' => KeyCode::Backspace,
            '\u{13}' => {
                app.intercept_task_editor_key(KeyEvent::new(
                    KeyCode::Char('s'),
                    KeyModifiers::CONTROL,
                ));
                continue;
            }
            ch => KeyCode::Char(ch),
        };
        assert!(app.intercept_task_editor_key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
}

/// The open new-task editor saves one task through the real daemon, then the
/// same editor edits it and a clean exit leaves it alone (WI 0150).
async fn create_and_edit_through_the_editor(
    app: &mut App,
    gateway: &dyn awman::command::commands::squad::gateway::TaskGateway,
) {
    use awman::command::dispatch::FrontendAction;
    use awman::data::squad_task_editor::TaskEditorState;
    let tasks = |app: &App| app.squad.dashboard.snapshot.lock().unwrap().tasks.clone();
    // Details: name, then the multiline description.
    keys(app, "\n\nnightly\n\t\nTidy up\nπ 日本\u{13}r");
    tick_until(app, "the admitted draft", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.save_offered())
    });
    keys(app, "s");
    tick_until(app, "the saved task", |app| {
        app.task_editor().is_none() && !tasks(app).is_empty()
    });
    assert_eq!(
        app.status_bar.notice.as_deref(),
        Some("Task nightly was saved.")
    );
    let created = tasks(app).remove(0);
    assert_eq!(created.name, "nightly");
    assert_eq!(created.description, "Tidy up\nπ 日本");
    assert_eq!((&created.agent, &created.model), (&None, &None));

    let edit = || {
        CommandCatalogue::get()
            .action_input(FrontendAction::EditSquadTask, Some(created.id.as_str()))
    };
    app.spawn_in_dashboard(edit());
    tick_until(app, "the editor on the task", |app| {
        app.task_editor().is_some_and(|editor| !editor.is_new())
    });
    // Out without a change: no question, no write, no failure shown.
    keys(app, "\u{1b}");
    assert!(app.task_editor().is_none());
    tick_until(app, "the closed editor's command", |app| {
        app.active_tab().command_result_rx.is_none()
    });
    let kept = tasks(app).remove(0);
    assert_eq!(
        (&kept.id, &kept.description, kept.interval_secs),
        (&created.id, &created.description, created.interval_secs)
    );

    app.spawn_in_dashboard(edit());
    tick_until(app, "the editor on the task again", |app| {
        app.task_editor().is_some()
    });
    // An invalid interval goes through the command's real preview. It leaves
    // the draft editable and cannot alter the persisted task.
    keys(app, "\n\t\t\n\u{8}\u{8}\u{8}soon\nr");
    tick_until(app, "the rejected interval", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.interval() == "soon" && !editor.issues.is_empty())
    });
    let editor = app.task_editor().unwrap();
    assert!(!editor.save_offered());
    assert_eq!(tasks(app)[0].interval_secs, created.interval_secs);

    // Escape from the section and keep the dirty draft, then repair only
    // the interval without visiting any of the other sections.
    keys(app, "\u{1b}\u{1b}k");
    assert_eq!(app.task_editor().unwrap().interval(), "soon");
    // Enter review, follow its first problem to the interval, then edit it.
    keys(app, "\n\n\n\u{8}\u{8}\u{8}\u{8}2h\nr");
    tick_until(app, "the admitted edit", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.save_offered())
    });
    keys(app, "s");
    tick_until(app, "the edited task", |app| {
        app.task_editor().is_none()
            && tasks(app)
                .first()
                .is_some_and(|task| task.interval_secs == 7200)
    });

    tick_until(app, "the completed edit command", |app| {
        app.active_tab().command_result_rx.is_none()
    });
    app.spawn_in_dashboard(edit());
    tick_until(app, "the editor before a concurrent change", |app| {
        app.task_editor().is_some()
    });
    keys(app, "\n\t\t\n\u{8}\u{8}3h\nr");
    tick_until(app, "the preview before a concurrent change", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.save_offered())
    });
    gateway
        .update(
            &created.name,
            awman::command::commands::squad::gateway::UpdateTask {
                interval_secs: Some(3600),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    keys(app, "s");
    tick_until(app, "the conflict", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.state == TaskEditorState::Stale)
    });
    assert_eq!(app.task_editor().unwrap().interval(), "3h");
    assert!(!app.task_editor().unwrap().save_offered());
    keys(app, "r");
    tick_until(app, "the rebased preview", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.save_offered())
    });
    keys(app, "s");
    tick_until(app, "the rebased save", |app| {
        app.task_editor().is_none()
            && tasks(app)
                .first()
                .is_some_and(|task| task.interval_secs == 10800)
    });

    tick_until(app, "the completed rebase command", |app| {
        app.active_tab().command_result_rx.is_none()
    });
    app.spawn_in_dashboard(edit());
    tick_until(app, "the editor before deletion", |app| {
        app.task_editor().is_some()
    });
    keys(app, "\n\t\t\n\u{8}\u{8}4h\nr");
    tick_until(app, "the preview before deletion", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.save_offered())
    });
    gateway.delete(&created.name).await.unwrap();
    keys(app, "s");
    tick_until(app, "the deleted task", |app| {
        app.task_editor()
            .is_some_and(|editor| editor.state == TaskEditorState::Deleted)
    });
    assert_eq!(app.task_editor().unwrap().interval(), "4h");
    assert!(gateway.list().await.unwrap().is_empty());
    keys(app, "\u{1b}\u{1b}d");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entering_squad_enables_the_feature_on_an_already_running_daemon() {
    use awman::frontend::tui::dialogs::Dialog;
    for ask in [true, false] {
        let s = support::sandbox(
            "frontend::squad_tabs::entering_squad_enables_the_feature_on_an_already_running_daemon",
        );
        let env = support::env_snapshot(&s);
        let path = awman::data::config::file::global_config_path(&env).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            br#"{"daemon":{"features":{"squad":{"enabled":false}}}}"#,
        )
        .unwrap();
        let daemon = Backend::start(BackendKind::Daemon, &s).await;
        let session = Session::open_at_directory_root(
            s.work(),
            SessionOpenOptions {
                env: Some(env.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let own_env = env.clone();
        let own = LocalInstanceBackend::open(InstanceParts {
            catalogue: CommandCatalogue::get(),
            engines: Engines::for_env(env.clone()).unwrap(),
            session_manager: Arc::new(SessionManager::in_memory(env)),
            runtime: tokio::runtime::Handle::current(),
            env: Arc::new(move || own_env.clone()),
            presentation: Arc::new(TuiPresentation),
        });
        let mut app = App::with_backend(
            own,
            Tab::new(session.clone()),
            tokio::runtime::Handle::current(),
        );
        app.squad.set_connector(Arc::new(DaemonSquadConnector::new(
            session,
            CommandCatalogue::get(),
        )));
        // Passive startup does not change the feature setting.
        app.discover_squad();
        tick_until(
            &mut app,
            "passive discovery of the disabled feature",
            |app| matches!(app.squad.status, SquadEntryStatus::Disconnected { .. }),
        );
        assert!(app.active_dialog.is_none());
        assert!(!app.squad_selected());
        app.enter_squad_project(ask);
        if ask {
            tick_until(&mut app, "enable confirmation", |app| {
                matches!(
                    app.active_dialog,
                    Some(Dialog::SquadStartConfirm {
                        enable_config: true,
                        start_daemon: false
                    })
                )
            });
            app.start_squad_daemon();
        }
        tick_until(&mut app, "enabled Squad connected", |app| {
            app.squad.connected()
        });
        assert!(app.squad_selected());
        assert!(app.is_dashboard(app.active_tab()));
        assert!(app.active_dialog.is_none());
        close(app);
        daemon.shutdown().await;
        s.finish();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_backends_show_the_same_daemons_squad_group() {
    let s =
        support::sandbox("frontend::squad_tabs::both_backends_show_the_same_daemons_squad_group");
    let env = support::env_snapshot(&s);
    // Squad is enabled before the daemon starts; the backend fixture keeps
    // every other global field.
    let path = awman::data::config::file::global_config_path(&env).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({"daemon":{"features":{"squad":{"enabled":true}}}}))
            .unwrap(),
    )
    .unwrap();
    let daemon = Backend::start(BackendKind::Daemon, &s).await;

    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let own_env = env.clone();
    let own = LocalInstanceBackend::open(InstanceParts {
        catalogue: CommandCatalogue::get(),
        engines: Engines::for_env(env.clone()).unwrap(),
        session_manager: Arc::new(SessionManager::in_memory(env.clone())),
        runtime: tokio::runtime::Handle::current(),
        env: Arc::new(move || own_env.clone()),
        presentation: Arc::new(TuiPresentation),
    });
    let mut app = App::with_backend(
        own,
        Tab::new(session.clone()),
        tokio::runtime::Handle::current(),
    );
    app.squad.set_connector(Arc::new(DaemonSquadConnector::new(
        session.clone(),
        CommandCatalogue::get(),
    )));

    // The daemon runs, so selecting Squad connects without asking.
    app.select_squad_project();
    assert!(app.active_dialog.is_none());
    tick_until(&mut app, "the Squad connection", |app| {
        app.squad.status == SquadEntryStatus::Connected
    });
    let link = app.squad.backend().expect("connected").clone();
    tick_until(&mut app, "the resident tab set", |_| {
        link.engine_tab_order()
            .is_some_and(|order| order.tabs.len() == 1)
    });
    // The TUI's own projects stay on its builtin instance.
    assert_eq!(app.backend.kind(), InstanceKind::Builtin);
    assert!(app.tabs.iter().all(|tab| tab.host == TabHost::Own));
    // The dashboard is first and alone; the task list comes from the daemon.
    let visible = app.visible_tab_indices();
    assert_eq!(visible.len(), 1);
    assert!(app.is_dashboard(&app.tabs[visible[0]]));
    tick_until(&mut app, "the dashboard's task list", |app| {
        app.squad
            .dashboard
            .snapshot
            .lock()
            .is_ok_and(|snapshot| snapshot.loaded && snapshot.error.is_none())
    });

    // The dashboard refuses to close with its reason; the TUI stays.
    let tabs = app.tabs.len();
    app.close_active_tab();
    assert_eq!(app.tabs.len(), tabs);
    assert!(!app.should_quit);
    assert_eq!(app.status_bar.notice.as_deref(), Some(DASHBOARD_REFUSAL));

    // The same daemon also owns a second TUI's ordinary engine instance.
    use awman::command::instance::remote::{RemoteInstanceBackend, RemoteOpen};
    use awman::command::instance::{backend::InstanceBackend, InitialTabOpened, InitialTabSpec};
    use awman::data::frontend_protocol::*;
    let paths = awman::data::fs::DataPaths::from_env(&env).unwrap().daemon();
    let endpoint = awman::engine::remote::local::discover(&paths)
        .unwrap()
        .unwrap();
    let hello = Hello {
        access: Default::default(),
        protocol: FRONTEND_SUBPROTOCOL.into(),
        build: "test".into(),
        kind: FrontendKindWire::Tui,
        role: FrontendRole::Primary,
        annotations: Default::default(),
        cwd: s.work().to_path_buf(),
        argv: vec!["awman".into()],
        env: HelloEnv::from_pairs(s.env().iter().map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })),
        term_size: TermSize { cols: 80, rows: 24 },
        stdin_is_tty: false,
        stdout_is_tty: false,
        view: None,
        resume: None,
    };
    let backend = RemoteInstanceBackend::connect(RemoteOpen::primary(
        &endpoint,
        hello,
        env.clone(),
        CommandCatalogue::get(),
    ))
    .await
    .unwrap();
    let InitialTabOpened::Normal { tab } = backend.open_initial(InitialTabSpec::Session {
        session: session.clone(),
        fatal_startup_error: true,
        pty_size: (80, 24),
    }) else {
        panic!("expected normal initial tab")
    };
    let (tab, startup) = Tab::from_opened(tab);
    let mut other = App::with_backend(backend, tab, tokio::runtime::Handle::current());
    other.bind_startup(0, startup, (80, 24));
    let dashboard_env = env.clone();
    let dashboard_backend = LocalInstanceBackend::open(InstanceParts {
        catalogue: CommandCatalogue::get(),
        engines: Engines::for_env(env.clone()).unwrap(),
        session_manager: Arc::new(SessionManager::in_memory(env.clone())),
        runtime: tokio::runtime::Handle::current(),
        env: Arc::new(move || dashboard_env.clone()),
        presentation: Arc::new(TuiPresentation),
    });
    other.squad.set_dashboard_backend(Some(dashboard_backend));
    other
        .squad
        .set_connector(Arc::new(DaemonSquadConnector::new(
            session,
            CommandCatalogue::get(),
        )));
    other.select_squad_project();
    tick_until(&mut other, "the daemon TUI's Squad connection", |app| {
        app.squad.status == SquadEntryStatus::Connected
    });
    let other_link = other.squad.backend().expect("connected").clone();
    assert_eq!(other_link.instance_id(), link.instance_id());
    assert_eq!(other_link.engine_tab_order(), link.engine_tab_order());
    tick_until(&mut other, "the second task list", |app| {
        app.squad
            .dashboard
            .snapshot
            .lock()
            .is_ok_and(|snapshot| snapshot.loaded && snapshot.error.is_none())
    });
    assert_eq!(
        app.squad.dashboard.snapshot.lock().unwrap().tasks,
        other.squad.dashboard.snapshot.lock().unwrap().tasks
    );
    assert!(matches!(other.backend.kind(), InstanceKind::Daemon { .. }));
    let dashboard_session = other.squad.dashboard_session.unwrap();
    other.spawn_in_dashboard(
        CommandCatalogue::get()
            .action_input(awman::command::dispatch::FrontendAction::NewSquadTask, None),
    );
    tick_until(&mut other, "the dashboard's task editor", |app| {
        app.task_editor().is_some_and(|editor| editor.is_new())
    });
    assert!(
        other.backend.tab_id(&dashboard_session).is_none(),
        "the task editor's command must not create a closable tab in the daemon-backed TUI instance"
    );
    let gateway =
        awman::command::commands::squad::client::DaemonSquadClient::new(daemon.client().clone());
    create_and_edit_through_the_editor(&mut other, &gateway).await;
    close(app);
    close(other);
    drop(link);
    drop(other_link);
    daemon.shutdown().await;
    s.finish();
}

/// Drives two production remote presenters on a private owner-only socket.
/// The deterministic command frontend supplies the real run feeds and hub
/// terminal, so no container engine or host agent is needed.
/// hygiene-allow(H4): the Unix socket lives in the sandbox's private sock_dir,
/// is closed by the owned server task and is removed before finishing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_live_presenters_restore_and_transfer_the_same_task_terminal() {
    use awman::command::commands::mount_scope::MountScopeDecision;
    use awman::command::commands::squad::evaluation::{SquadRunFrontends, SquadRunStart};
    use awman::command::headless::HeadlessDefaults;
    use awman::command::instance::{
        backend::InstanceBackend,
        frontend::PlainPresentation,
        remote::{RemoteInstanceBackend, RemoteOpen},
        squad_tab_set::SquadTabSet,
        StartupRun,
    };
    use awman::command::interaction::InteractionDecision;
    use awman::data::config::daemon::Interaction;
    use awman::data::daemon_state::RequestOrigin;
    use awman::data::ids::TaskId;
    use awman::engine::agent_runtime::frontend::AgentStatus;
    use awman::frontend::api::routes::{build_router_for_listener, ListenerPolicy};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    const DEADLINE: Duration = Duration::from_secs(10);

    let s = support::sandbox(
        "frontend::squad_tabs::two_live_presenters_restore_and_transfer_the_same_task_terminal",
    );
    let api = crate::daemon::support::Api::with_config(
        &s,
        serde_json::json!({"daemon":{"features":{"squad":{"enabled":false}}}}),
    )
    .await;
    let env = support::env_snapshot(&s);
    let host = api.api.runtime.engine_host();
    let set = SquadTabSet::start(
        host.clone(),
        api.api.runtime.engines().clone(),
        env.clone(),
        Arc::new(PlainPresentation),
        api.api.runtime.core().task_store().clone(),
    )
    .unwrap();
    let dir = s.sock_dir().join("sync");
    awman::data::fs::private_files::create_private_dir(&dir).unwrap();
    let address = dir.join("frontend.sock");
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    std::fs::set_permissions(&address, std::fs::Permissions::from_mode(0o600)).unwrap();
    let router = build_router_for_listener(api.api.clone(), ListenerPolicy::Local)
        .layer(axum::Extension(
            awman::frontend::api::local::OwnerAuthenticated,
        ))
        .layer(axum::Extension(RequestOrigin::OwnerSocket));
    let stopping = tokio_util::sync::CancellationToken::new();
    let stop = stopping.clone();
    let service = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .unwrap();
    });
    let open = || RemoteOpen {
        address: address.clone(),
        pid: std::process::id(),
        hello: crate::squad::resident::hello(),
        create: false,
        instance_id: Some(set.id().clone()),
        catalogue: CommandCatalogue::get(),
        env: env.clone(),
        present_engine_tabs: true,
    };
    let first = RemoteInstanceBackend::connect(open()).await.unwrap();
    let task: awman::data::fs::Task = serde_json::from_value(serde_json::json!({
        "id": TaskId::new(), "name": "daily", "description": "daily upkeep",
        "repo_scope": s.work(), "mount_scope": "directory", "overlays": [],
        "interval_secs": 3600, "status": "active", "created_at": awman_time::Utc::now(),
        "updated_at": awman_time::Utc::now()
    }))
    .unwrap();
    let store = api.api.runtime.core().task_store();
    store.create(&task).unwrap();
    let run_id = store
        .start_run(&task.id, None, awman_time::Utc::now())
        .unwrap();
    let run = SquadRunStart {
        task: task.id.clone(),
        task_name: "daily".into(),
        run_id,
        session: Session::open_squad_root(&env).unwrap(),
        run_log_dir: s.work().to_owned(),
        preset: HeadlessDefaults::captured(MountScopeDecision::MountCurrentDirOnly),
        cancel: Default::default(),
        interaction: InteractionDecision {
            interaction: Interaction::Interactive,
            pty_size: Some((80, 24)),
        },
    };
    let mut frontend = set.run_frontend(&run).unwrap();
    frontend.report_status(AgentStatus::Running {
        container_name: "leader".into(),
    });
    let mut producer = frontend.take_io();
    frontend.yolo_countdown_started("leader", Default::default());
    frontend
        .yolo_countdown_tick("leader", Duration::from_secs(12), Duration::from_secs(15))
        .unwrap();
    host.pump_at(Instant::now());
    let tab = host.snapshot(set.id()).unwrap().tabs.remove(1);
    let terminal = tab.slots[0].terminal_id.clone().unwrap();
    producer
        .stdout
        .send(b"shared leader output".to_vec())
        .unwrap();
    let hub = api.api.runtime.core().terminal_hub();
    awman_test_support::wait_for("producer terminal output", DEADLINE, || {
        hub.snapshot(&terminal).unwrap().has_output.then_some(())
    });
    let second = RemoteInstanceBackend::connect(open()).await.unwrap();
    // Each viewer applies order revisions on its own connection, so one can be a
    // revision behind the other when both already list the task. Wait for the
    // two to converge on one order.
    awman_test_support::wait_for("both viewers agree on the task order", DEADLINE, || {
        let a = first.engine_tab_order()?;
        let b = second.engine_tab_order()?;
        (a.tabs.contains(&tab.tab_id) && a == b).then_some(())
    });
    let mut first_tab = first.claim_engine_tab(&tab.tab_id).unwrap().opened;
    let mut second_tab = second.claim_engine_tab(&tab.tab_id).unwrap().opened;
    awman_test_support::wait_for("both viewers see the countdown", DEADLINE, || {
        let a = first_tab.feeds.yolo_state.lock().unwrap().clone();
        let b = second_tab.feeds.yolo_state.lock().unwrap().clone();
        (a == tab.yolo && b == tab.yolo).then_some(())
    });
    let StartupRun::Started(ref mut a) = first_tab.startup else {
        panic!("first task is not running")
    };
    let StartupRun::Started(ref mut b) = second_tab.startup else {
        panic!("second task is not running")
    };
    async fn screen(io: &mut awman::command::instance::feeds::ContainerSlotIo) -> String {
        let mut slot = awman::frontend::tui::tabs::ContainerSlot::new(
            String::new(),
            awman::data::launch_metadata::LaunchMetadata::new(
                awman::data::launch_metadata::LaunchId::new(),
                Default::default(),
            ),
            0,
        );
        tokio::time::timeout(DEADLINE, async {
            loop {
                let bytes = io.stdout_rx.recv().await.expect("terminal output");
                slot.vt100_parser.process(&bytes);
                let contents = slot.vt100_parser.screen().contents();
                if contents.contains("shared leader output") {
                    return contents;
                }
            }
        })
        .await
        .unwrap()
    }
    let (a_screen, b_screen) = tokio::join!(screen(&mut a.slot_io), screen(&mut b.slot_io));
    assert_eq!(a_screen, b_screen);
    assert!(
        !hub.has_input_holder(&terminal).unwrap(),
        "joining a tab does not claim input"
    );
    // The ordinary attach command resolves this exact task run and opens
    // its existing instance view, rather than constructing another workflow.
    use awman::data::fs::daemon_sidecar::{ServerSidecar, SidecarTransport, SidecarTransportKind};
    use awman::engine::remote::local::LocalEndpoint;
    use awman::frontend::tui::owner_views::{connect_at, OwnerViewConnector};
    struct Connector(LocalEndpoint);
    #[async_trait::async_trait]
    impl OwnerViewConnector for Connector {
        async fn connect(
            &self,
            request: &awman::data::terminal::WorkflowOwnerView,
            session: &Session,
        ) -> Result<Arc<dyn InstanceBackend>, String> {
            connect_at(&self.0, request, session).await
        }
    }
    let own_env = env.clone();
    let own = LocalInstanceBackend::open(InstanceParts {
        catalogue: CommandCatalogue::get(),
        engines: Engines::for_env(env.clone()).unwrap(),
        session_manager: Arc::new(SessionManager::in_memory(env.clone())),
        runtime: tokio::runtime::Handle::current(),
        env: Arc::new(move || own_env.clone()),
        presentation: Arc::new(TuiPresentation),
    });
    own.set_squad_gateway(api.api.runtime.squad().gateway.clone());
    let source = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(env.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let previous = source.id();
    let mut app = App::with_backend(own, Tab::new(source), tokio::runtime::Handle::current());
    app.owner_views
        .set_connector(Arc::new(Connector(LocalEndpoint {
            address: address.clone(),
            pid: std::process::id(),
            sidecar: ServerSidecar::current(
                std::process::id(),
                SidecarTransport {
                    kind: SidecarTransportKind::UnixSocket,
                    address: address.to_string_lossy().into_owned(),
                },
            ),
        })));
    use awman::command::dispatch::Dispatch;
    use awman::frontend::tui::command_frontend::TuiCommandFrontend;
    for (command, read_only) in [
        (format!("attach {} --read-only", task.id), true),
        ("squad attach daily".into(), false),
    ] {
        app.spawn_command(
            Dispatch::<TuiCommandFrontend>::parse_command_box_input(&command).unwrap(),
        );
        tick_until(&mut app, "the authoritative workflow view", |app| {
            app.active_owner_view()
                && app.active_tab().shared.yolo_state.lock().unwrap().as_ref() == tab.yolo.as_ref()
                && app.active_tab().focused_slot().is_some_and(|slot| {
                    slot.vt100_parser
                        .screen()
                        .contents()
                        .contains("shared leader output")
                })
        });
        assert_eq!(app.visible_tab_indices().len(), 2);
        assert!(!hub.has_input_holder(&terminal).unwrap());
        if read_only {
            let slot = app.active_tab().focused_slot().unwrap();
            let cols = hub.get(&terminal).unwrap().cols;
            slot.container_stdin_tx
                .as_ref()
                .unwrap()
                .send(b"forbidden".to_vec())
                .unwrap();
            slot.container_resize_tx
                .as_ref()
                .unwrap()
                .send((119, 39))
                .unwrap();
            slot.container_claim_tx
                .as_ref()
                .unwrap()
                .send(Some((119, 39)))
                .unwrap();
            app.active_tab()
                .shared
                .yolo_cancel_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            tick_until(&mut app, "read-only input and countdown refusal", |app| {
                app.status_bar
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.contains("control_read_only"))
                    && app
                        .active_tab()
                        .shared
                        .status_log
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|line| line.text.contains("viewer is read-only"))
            });
            assert!(producer.stdin_rx.try_recv().is_err());
            assert!(!hub.has_input_holder(&terminal).unwrap());
            assert_eq!(hub.get(&terminal).unwrap().cols, cols);
            assert_eq!(host.snapshot(set.id()).unwrap().tabs[1].yolo, tab.yolo);
        } else {
            app.active_tab()
                .focused_slot()
                .unwrap()
                .container_stdin_tx
                .as_ref()
                .unwrap()
                .send(b"authorized owner view".to_vec())
                .unwrap();
            assert_eq!(
                tokio::time::timeout(DEADLINE, producer.stdin_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                b"authorized owner view"
            );
        }
        app.close_active_tab();
        assert!(!app.should_quit);
        assert_eq!(app.active_tab().session_id, previous);
        assert!(host
            .snapshot(set.id())
            .unwrap()
            .tabs
            .iter()
            .any(|t| t.tab_id == tab.tab_id));
        assert!(!run.cancel.is_cancelled());
        awman_test_support::wait_for(
            "detached viewer released its terminal grant",
            DEADLINE,
            || (!hub.has_input_holder(&terminal).unwrap()).then_some(()),
        );
    }
    a.slot_io.stdin_tx.send(b"first".to_vec()).unwrap();
    assert_eq!(
        tokio::time::timeout(DEADLINE, producer.stdin_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        b"first"
    );
    a.slot_io
        .claim_tx
        .as_ref()
        .unwrap()
        .send(Some((99, 29)))
        .unwrap();
    awman_test_support::wait_for("first viewer resize", DEADLINE, || {
        (hub.get(&terminal).unwrap().cols == 99).then_some(())
    });
    b.slot_io
        .claim_tx
        .as_ref()
        .unwrap()
        .send(Some((104, 34)))
        .unwrap();
    awman_test_support::wait_for("second viewer resize", DEADLINE, || {
        (hub.get(&terminal).unwrap().cols == 104).then_some(())
    });
    b.slot_io.stdin_tx.send(b"second".to_vec()).unwrap();
    assert_eq!(
        tokio::time::timeout(DEADLINE, producer.stdin_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        b"second"
    );
    // The real remote presenters see one pending board, including a late
    // subscriber with no prior presentation history. Competing responses
    // use the existing dialog arbitration rather than a local board driver.
    use awman::data::dialog::{DialogRequest, DialogResponse, WorkflowChoice};
    use awman::data::workflow_state::WorkflowState;
    use awman::engine::workflow::actions::{AvailableActions, NextAction};
    let cancellation = run.cancel.clone().drop_guard();
    let board = tokio::task::spawn_blocking(move || {
        frontend.show_workflow_control_board(
            &WorkflowState::new("shared".into(), &[], "hash".into(), None),
            &AvailableActions {
                requested_by_user: true,
                can_finish_workflow: true,
                ..Default::default()
            },
        )
    });
    let pending = awman_test_support::wait_for("producer's single board", DEADLINE, || {
        host.snapshot(set.id()).unwrap().pending_dialogs.pop()
    });
    // A whole-run attach during a pending decision restores the actual
    // decision. Closing that view leaves the producer's board unanswered.
    app.spawn_command(
        Dispatch::<TuiCommandFrontend>::parse_command_box_input("squad attach daily").unwrap(),
    );
    tick_until(&mut app, "attached owner shows the pending board", |app| {
        app.active_owner_view()
            && matches!(
                app.active_dialog,
                Some(awman::frontend::tui::dialogs::Dialog::WorkflowControlBoard(
                    _
                ))
            )
    });
    app.close_active_tab();
    assert_eq!(app.active_tab().session_id, previous);
    assert!(host
        .snapshot(set.id())
        .unwrap()
        .pending_dialogs
        .iter()
        .any(|dialog| dialog.dialog_id == pending.dialog_id));
    app.spawn_command(
        Dispatch::<TuiCommandFrontend>::parse_command_box_input(&format!(
            "attach {} --read-only",
            task.id
        ))
        .unwrap(),
    );
    tick_until(&mut app, "read-only view sees the pending board", |app| {
        app.active_owner_view()
            && matches!(
                app.active_dialog,
                Some(awman::frontend::tui::dialogs::Dialog::WorkflowControlBoard(
                    _
                ))
            )
    });
    let Some(awman::frontend::tui::dialogs::Dialog::WorkflowControlBoard(board_view)) =
        &app.active_dialog
    else {
        panic!("missing read-only board")
    };
    assert!(board_view.choices.iter().all(|choice| !choice.available));
    assert!(board_view.choices.iter().any(|choice| choice
        .unavailable_reason
        .as_ref()
        .is_some_and(|reason| reason.contains("read-only"))));
    // Exercise the server's refusal independently of the TUI key restriction.
    app.active_tab()
        .dialog_response_tx
        .as_ref()
        .unwrap()
        .send(DialogResponse::Workflow(WorkflowChoice::Abort))
        .unwrap();
    tick_until(&mut app, "read-only board reply was refused", |app| {
        app.status_bar
            .notice
            .as_ref()
            .is_some_and(|notice| notice.contains("control_read_only"))
    });
    assert!(host
        .snapshot(set.id())
        .unwrap()
        .pending_dialogs
        .iter()
        .any(|dialog| dialog.dialog_id == pending.dialog_id));
    let third = RemoteInstanceBackend::connect(open()).await.unwrap();
    let third_tab = third.claim_engine_tab(&tab.tab_id).unwrap().opened;
    let StartupRun::Started(joined) = &third_tab.startup else {
        panic!("late viewer did not adopt the run")
    };
    for feeds in [&a.feeds, &b.feeds, &joined.feeds] {
        let request = awman_test_support::wait_for("current board in presenter", DEADLINE, || {
            feeds.dialog_request_rx.try_recv().ok()
        });
        assert!(matches!(request, DialogRequest::WorkflowControlBoard(_)));
        assert_eq!(request, pending.request);
    }
    let response = DialogResponse::Workflow(WorkflowChoice::FinishWorkflow);
    a.feeds.dialog_response_tx.send(response.clone()).unwrap();
    b.feeds.dialog_response_tx.send(response).unwrap();
    assert_eq!(
        tokio::time::timeout(DEADLINE, board)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        NextAction::FinishWorkflow
    );
    cancellation.disarm();
    assert!(host.snapshot(set.id()).unwrap().pending_dialogs.is_empty());
    tick_until(
        &mut app,
        "read-only viewer observes the authoritative decision close",
        |app| {
            !matches!(
                app.active_dialog,
                Some(awman::frontend::tui::dialogs::Dialog::WorkflowControlBoard(
                    _
                ))
            )
        },
    );
    app.close_active_tab();
    assert_eq!(app.active_tab().session_id, previous);
    drop(app);
    // Both task views use the ordinary close operation. The third viewer
    // never clicked close, but still loses the same tab and its live slot.
    first.close_tab(&first_tab.session.id());
    second.close_tab(&second_tab.session.id());
    awman_test_support::wait_for("all viewers observe the run tab close", DEADLINE, || {
        (run.cancel.is_cancelled()
            && [&first, &second, &third].iter().all(|backend| {
                backend
                    .engine_tab_order()
                    .is_some_and(|order| !order.tabs.contains(&tab.tab_id))
            }))
        .then_some(())
    });
    drop(third_tab);
    drop(third);
    drop(first_tab);
    drop(second_tab);
    drop(first);
    drop(second);
    set.stop();
    stopping.cancel();
    tokio::time::timeout(DEADLINE, service)
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_file(address).unwrap();
    std::fs::remove_dir(dir).unwrap();
    api.shutdown().await;
    s.finish();
}

/// Exercise the actual TUI's terminal input and redraw path with an owned
/// terminal and private daemon, including the old Ctrl-S interception.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_terminal_sidebar_tab_switch_and_resize() {
    use awman::data::launch_metadata::{LaunchId, LaunchMetadata};
    use awman::frontend::tui::tabs::ContainerSlot;
    use awman_test_support::{wait_for_with, Exit, PtyChild};

    fn screen(
        tui: &PtyChild,
        rows: u16,
        cols: u16,
        description: &str,
        predicate: impl Fn(&str) -> bool,
    ) {
        let contents = || {
            let mut slot =
                ContainerSlot::new(String::new(), LaunchMetadata::unknown(LaunchId::new()), 0);
            slot.vt100_parser.screen_mut().set_size(rows, cols);
            slot.vt100_parser.process(tui.output_so_far().as_bytes());
            slot.vt100_parser.screen().contents()
        };
        wait_for_with(
            description,
            Duration::from_secs(8),
            || predicate(&contents()).then_some(()),
            contents,
        );
    }

    let s = support::sandbox("frontend::squad_tabs::real_terminal_sidebar_tab_switch_and_resize");
    let env = support::env_snapshot(&s);
    let path = awman::data::config::file::global_config_path(&env).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        serde_json::to_vec(&serde_json::json!({"daemon":{"features":{"squad":{"enabled":true}}}}))
            .unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(s.work().join("other")).unwrap();
    let daemon = Backend::start(BackendKind::Daemon, &s).await;
    let mut tui = s
        .pty_command(support::awman_exe())
        .args(["--set", "tui.backend=builtin", "squad"])
        .size(36, 120)
        .spawn();
    screen(&tui, 36, 120, "dashboard selected at startup", |s| {
        s.contains("No squad tasks yet")
    });
    tui.write_all(b"\x14");
    screen(&tui, 36, 120, "new task editor", |s| {
        s.contains("New squad task") && s.contains("Review and save")
    });
    // Resize in the middle of a word: the field, its text and focus stay.
    tui.write_all(b"\r\rnight");
    screen(&tui, 36, 120, "name being typed", |s| s.contains("night"));
    tui.resize(16, 50);
    screen(&tui, 16, 50, "narrow editor", |s| s.contains("night"));
    tui.write_all(b"ly\r");
    screen(&tui, 16, 50, "committed name", |s| {
        s.contains("New squad task · nightly")
    });
    tui.resize(36, 120);
    screen(&tui, 36, 120, "wide editor again", |s| {
        s.contains("New squad task · nightly") && s.contains("Unsaved changes")
    });
    tui.write_all(b"\x1b");
    screen(&tui, 36, 120, "editor overview", |s| {
        s.contains("Leader and agent pool")
    });
    tui.write_all(b"\x1b");
    screen(&tui, 36, 120, "discard question", |s| s.contains("[d]"));
    tui.write_all(b"d");
    screen(&tui, 36, 120, "editor closed", |s| {
        s.lines()
            .nth(1)
            .is_some_and(|line| line.contains("dashboard"))
            && s.contains("No squad tasks yet")
            && !s.contains("New squad task")
            && !s.contains("aborted")
    });
    tui.write_all(b"\x10");
    let expanded_strip = |s: &str| {
        s.contains("default")
            && s.split_once("+ new project")
                .is_some_and(|(_, below)| below.contains("squad"))
    };
    screen(&tui, 36, 120, "expanded project strip", expanded_strip);
    tui.write_all(b"\x1b[A\x1b[A\r");
    screen(&tui, 36, 120, "default selected", |s| {
        s.contains("running: agents status")
            && !s.contains("No squad tasks yet")
            && !s.contains("+ New Project")
            && !s.contains("+ new project")
    });
    tui.write_all(b"\x14");
    screen(&tui, 36, 120, "ordinary directory dialog", |s| {
        s.contains("New Tab") && s.contains("Working directory:")
    });
    // Ctrl-S must leave the directory dialog in place. A subsequent path
    // and Enter opens that directory as an ordinary tab.
    tui.write_all(b"\x13/other\r");
    let active = |s: &str, name: &str| {
        s.lines()
            .next()
            .is_some_and(|line| line.contains(&format!("➡ {name}")))
    };
    screen(&tui, 36, 120, "second ordinary tab", |s| active(s, "other"));
    tui.write_all(b"\x01");
    screen(&tui, 36, 120, "previous tab", |s| active(s, "work"));
    tui.write_all(b"\x04");
    screen(&tui, 36, 120, "next tab", |s| active(s, "other"));
    let before_resize = tui.output_so_far().len();
    tui.resize(24, 80);
    awman_test_support::wait_for("resize redraw", Duration::from_secs(8), || {
        (tui.output_so_far().len() > before_resize).then_some(())
    });
    tui.write_all(b"\x10");
    screen(&tui, 24, 80, "resized project strip", expanded_strip);
    tui.write_all(b"\x1b[B\r");
    screen(&tui, 24, 80, "dashboard after resize", |s| {
        s.contains("No squad tasks yet")
    });
    // Complete a create and two edits in the actual terminal, using the
    // same private daemon and the dashboard's normal keyboard entry points.
    use awman::command::commands::squad::client::DaemonSquadClient;
    use awman::command::commands::squad::gateway::TaskGateway;
    let gateway = DaemonSquadClient::new(daemon.client().clone());
    tui.resize(36, 120);
    screen(&tui, 36, 120, "wide dashboard", |s| {
        s.contains("No squad tasks yet")
    });
    tui.write_all(b"n");
    screen(&tui, 36, 120, "create overview", |s| {
        s.contains("New squad task")
    });
    tui.write_all(b"\r\rnightly\r\x1b[B\r");
    screen(&tui, 36, 120, "description input", |s| {
        s.contains("Description: when the task acts")
    });
    tui.write_all("\x1b[200~Tidy up\r\nπ 日本\x1b[201~".as_bytes());
    screen(&tui, 36, 120, "pasted description", |s| s.contains("π"));
    tui.resize(18, 60);
    screen(&tui, 18, 60, "pasted description after resize", |s| {
        s.contains("π")
    });
    tui.write_all(b"\x13r");
    screen(&tui, 18, 60, "create preview", |s| s.contains("ready"));
    tui.resize(36, 120);
    screen(&tui, 36, 120, "create ready", |s| {
        s.contains("[Enter/s] save")
    });
    tui.write_all(b"s");
    screen(&tui, 36, 120, "task created", |s| {
        s.contains("nightly") && !s.contains("New squad task") && !s.contains("Review and save")
    });
    let created = gateway.get("nightly").await.unwrap();
    assert_eq!(created.description, "Tidy up\nπ 日本");

    for (interval, save) in [("2h", false), ("3h", true)] {
        tui.write_all(b"e");
        screen(&tui, 36, 120, "edit overview", |s| {
            s.contains("Squad task · nightly") && s.contains("Review and save")
        });
        tui.write_all(b"\r\x1b[B\x1b[B\r");
        screen(&tui, 36, 120, "interval input", |s| {
            s.contains("Interval (30m")
        });
        tui.write_all(b"\x7f\x7f");
        tui.write_all(interval.as_bytes());
        tui.write_all(b"\r");
        screen(&tui, 36, 120, "interval changed", |s| {
            s.contains(&format!("Every {interval}")) && s.contains("Unsaved changes")
        });
        if save {
            tui.write_all(b"r");
            screen(&tui, 36, 120, "edit ready", |s| {
                s.contains("[Enter/s] save")
            });
            tui.write_all(b"s");
        } else {
            tui.write_all(b"\x1b");
            screen(&tui, 36, 120, "edit overview again", |s| {
                s.contains("Leader and agent pool")
            });
            tui.write_all(b"\x1b");
            screen(&tui, 36, 120, "edit discard question", |s| {
                s.contains("Discard them and close")
            });
            tui.write_all(b"d");
        }
        screen(&tui, 36, 120, "edit closed", |s| {
            s.contains("nightly")
                && !s.contains("Squad task · nightly")
                && !s.contains("Review and save")
        });
        let task = gateway.get("nightly").await.unwrap();
        assert_eq!(task.id, created.id);
        assert_eq!(
            task.interval_secs,
            if save { 10_800 } else { created.interval_secs }
        );
    }
    tui.write_all(b"\x03");
    screen(
        &tui,
        36,
        120,
        "dashboard close opens quit confirmation",
        |s| s.contains("Quit awman?"),
    );
    tui.write_all(b"\x03");
    assert_eq!(tui.wait(Duration::from_secs(8)), Exit::Code(0));
    daemon.shutdown().await;
    s.finish();
}
