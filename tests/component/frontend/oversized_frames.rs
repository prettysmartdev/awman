//! One engine frame larger than `MAX_FRAME_BYTES` must never end a frontend's
//! session or cancel a run (issue 224). Every test drives the production
//! socket, relay and host with the TUI's own remote backend.
use crate::support;
use awman::command::commands::exec_workflow::ExecWorkflowCommandFrontend;
use awman::command::commands::mount_scope::MountScopeDecision;
use awman::command::commands::squad::evaluation::{SquadRunFrontends, SquadRunStart};
use awman::command::dispatch::catalogue::CommandCatalogue;
use awman::command::headless::HeadlessDefaults;
use awman::command::instance::{
    backend::{EngineTab, InstanceBackend},
    frontend::PlainPresentation,
    remote::{RemoteInstanceBackend, RemoteOpen},
    squad_tab_set::SquadTabSet,
};
use awman::command::interaction::InteractionDecision;
use awman::data::config::daemon::Interaction;
use awman::data::frontend_protocol::MAX_FRAME_BYTES;
use awman::data::ids::{RunId, TabId, TaskId};
use awman::data::message::{MessageLevel, UserMessage};
use awman::data::session::Session;
use awman_test_support::{wait_for_with, TestSandbox};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(10);

/// The daemon's production router on a private owner-only socket.
/// hygiene-allow(H4): the Unix socket lives in the sandbox's private sock_dir,
/// is closed by the owned server task and removed in `stop`.
struct OwnerSocket {
    address: std::path::PathBuf,
    stop: tokio_util::sync::CancellationToken,
    service: tokio::task::JoinHandle<()>,
}

impl OwnerSocket {
    fn serve(s: &TestSandbox, api: &crate::daemon::support::Api) -> Self {
        use awman::frontend::api::routes::{build_router_for_listener, ListenerPolicy};
        use std::os::unix::fs::PermissionsExt;
        let dir = s.sock_dir().join("frames");
        awman::data::fs::private_files::create_private_dir(&dir).unwrap();
        let address = dir.join("frontend.sock");
        let listener = tokio::net::UnixListener::bind(&address).unwrap();
        std::fs::set_permissions(&address, std::fs::Permissions::from_mode(0o600)).unwrap();
        let router = build_router_for_listener(api.api.clone(), ListenerPolicy::Local)
            .layer(axum::Extension(
                awman::frontend::api::local::OwnerAuthenticated,
            ))
            .layer(axum::Extension(
                awman::data::daemon_state::RequestOrigin::OwnerSocket,
            ));
        let stop = tokio_util::sync::CancellationToken::new();
        let stopped = stop.clone();
        let service = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(stopped.cancelled_owned())
                .await
                .unwrap();
        });
        Self {
            address,
            stop,
            service,
        }
    }

    async fn stop(self) {
        self.stop.cancel();
        self.service.await.unwrap();
        std::fs::remove_dir_all(self.address.parent().unwrap()).unwrap();
    }
}

/// A daemon's resident tab set served on a private owner socket, two task
/// runs with the frontends an `exec workflow` run gets, and a TUI viewing them.
struct World {
    api: crate::daemon::support::Api,
    set: Arc<SquadTabSet>,
    runs: Vec<(SquadRunStart, Box<dyn ExecWorkflowCommandFrontend>)>,
    tui: Arc<RemoteInstanceBackend>,
    tabs: Vec<(TabId, EngineTab)>,
    socket: OwnerSocket,
}

impl World {
    async fn start(s: &TestSandbox) -> Self {
        let api = crate::daemon::support::Api::with_config(
            s,
            serde_json::json!({"daemon":{"features":{"squad":{"enabled":false}}}}),
        )
        .await;
        let env = support::env_snapshot(s);
        let host = api.api.runtime.engine_host();
        let set = SquadTabSet::start(
            host.clone(),
            api.api.runtime.engines().clone(),
            env.clone(),
            Arc::new(PlainPresentation),
            api.api.runtime.core().task_store().clone(),
        )
        .unwrap();
        let socket = OwnerSocket::serve(s, &api);
        let runs: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|name| {
                let run = SquadRunStart {
                    task: TaskId::new(),
                    task_name: name.into(),
                    run_id: RunId::new(),
                    session: Session::open_squad_root(&env).unwrap(),
                    run_log_dir: s.work().to_owned(),
                    preset: HeadlessDefaults::captured(MountScopeDecision::MountCurrentDirOnly),
                    cancel: Default::default(),
                    interaction: InteractionDecision {
                        interaction: Interaction::Interactive,
                        pty_size: Some((80, 24)),
                    },
                };
                let frontend = set.run_frontend(&run).unwrap();
                (run, frontend)
            })
            .collect();
        let tab_ids: Vec<TabId> = host.snapshot(set.id()).unwrap().tabs[1..]
            .iter()
            .map(|tab| tab.tab_id.clone())
            .collect();
        assert_eq!(tab_ids.len(), 2);
        let tui = RemoteInstanceBackend::connect(RemoteOpen {
            address: socket.address.clone(),
            pid: std::process::id(),
            hello: crate::squad::resident::hello(),
            create: false,
            instance_id: Some(set.id().clone()),
            catalogue: CommandCatalogue::get(),
            env,
            present_engine_tabs: true,
        })
        .await
        .unwrap();
        let tabs = tab_ids
            .into_iter()
            .map(|id| {
                let tab = wait_for_with(
                    "the TUI's view of a run tab",
                    DEADLINE,
                    || tui.claim_engine_tab(&id),
                    || format!("{:?}", tui.health()),
                );
                (id, tab)
            })
            .collect();
        Self {
            api,
            set,
            runs,
            tui,
            tabs,
            socket,
        }
    }

    fn say(&mut self, run: usize, text: impl Into<String>) {
        self.runs[run].1.write_message(UserMessage {
            level: MessageLevel::Info,
            text: text.into(),
        });
    }

    /// The status lines the TUI shows for a run's tab.
    fn shown(&self, run: usize) -> Vec<String> {
        let log = self.tabs[run].1.opened.feeds.status_log.lock().unwrap();
        log.iter().map(|line| line.text.clone()).collect()
    }

    /// Wait until the TUI shows `text` in a run's tab. The TUI losing its
    /// engine fails at once, with the loss as the reason.
    fn wait_shown(&self, run: usize, text: &str) {
        wait_for_with(
            "a status line in the TUI",
            DEADLINE,
            || {
                self.tui
                    .health()
                    .expect("the TUI must keep its engine connection");
                self.shown(run)
                    .iter()
                    .any(|line| line == text)
                    .then_some(())
            },
            || format!("waiting for {text:?} in run {run}"),
        );
    }

    /// The TUI never lost or re-made its connection and no run was cancelled.
    fn assert_undisturbed(&self) {
        self.tui.health().expect("the TUI is still connected");
        assert_eq!(self.tui.reconnects(), 0, "the connection was kept");
        for (run, _) in &self.runs {
            assert!(
                !run.cancel.is_cancelled(),
                "{} was cancelled",
                run.task_name
            );
        }
    }

    async fn finish(self, s: TestSandbox) {
        let Self {
            api,
            set,
            runs,
            tui,
            tabs,
            socket,
        } = self;
        drop((tabs, tui, runs, set));
        socket.stop().await;
        api.shutdown().await;
        s.finish();
    }
}

/// The issue's own case: a status message larger than a frame in one tab.
/// The TUI shows it cut, stays connected, and both runs go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_status_message_over_the_frame_limit_keeps_the_tui_and_every_run() {
    let s = support::sandbox(
        "frontend::oversized_frames::a_status_message_over_the_frame_limit_keeps_the_tui_and_every_run",
    );
    let mut world = World::start(&s).await;
    world.say(0, "before");
    world.wait_shown(0, "before");

    world.say(0, "x".repeat(MAX_FRAME_BYTES + 1));
    world.say(0, "after in the same tab");
    world.say(1, "after in the other tab");
    world.wait_shown(0, "after in the same tab");
    world.wait_shown(1, "after in the other tab");

    let shown = world.shown(0);
    let cut = shown
        .iter()
        .find(|line| line.starts_with("xxxx"))
        .expect("the long line is shown");
    assert!(cut.ends_with("[truncated]"));
    assert!(cut.len() < 8192, "{} bytes shown", cut.len());
    world.assert_undisturbed();
    world.finish(s).await;
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The backstop: a frame nothing bounded where it was built (here a workflow
/// view whose step name alone is larger than a frame) is dropped and logged
/// by type, size and tab, the TUI catches up from a snapshot on the same
/// connection, and later updates arrive in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frame_that_cannot_fit_is_dropped_logged_and_resynced_from_a_snapshot() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_writer(move || writer.clone())
        .init();
    let s = support::sandbox(
        "frontend::oversized_frames::a_frame_that_cannot_fit_is_dropped_logged_and_resynced_from_a_snapshot",
    );
    let mut world = World::start(&s).await;
    let name = "step-".to_string() + &"n".repeat(MAX_FRAME_BYTES);
    let step: awman::data::workflow_definition::WorkflowStep =
        serde_json::from_value(serde_json::json!({"name": name, "prompt_template": "go"})).unwrap();
    let state = awman::data::workflow_state::WorkflowState::new(
        "huge".into(),
        &[step],
        "hash".into(),
        None,
    );
    world.runs[0].1.report_workflow_state(&state);
    world.say(0, "after the workflow view");
    world.say(1, "the other tab");
    world.wait_shown(0, "after the workflow view");
    world.wait_shown(1, "the other tab");

    // The dropped delta's state reached the TUI through the snapshot.
    wait_for_with(
        "the workflow view from the snapshot",
        DEADLINE,
        || {
            world.tui.health().expect("the TUI is still connected");
            let view = world.tabs[0].1.opened.feeds.workflow.snapshot().view?;
            (view.steps.len() == 1 && view.steps[0].name == name).then_some(())
        },
        String::new,
    );
    // Updates after the resync still apply, once each and in order.
    world.say(0, "later");
    world.wait_shown(0, "later");
    assert_eq!(
        world.shown(0),
        ["after the workflow view", "later"],
        "no line was lost or repeated around the resync"
    );
    world.assert_undisturbed();

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let line = text
        .lines()
        .find(|line| line.contains("engine frame exceeds the frame limit and was not sent"))
        .unwrap_or_else(|| panic!("no log line for the dropped frame in:\n{text}"));
    assert!(line.contains("frame=delta.workflow "), "{line}");
    assert!(line.contains(&format!("tab={}", world.tabs[0].0)), "{line}");
    let bytes: usize = line
        .split("bytes=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no encoded size in {line}"));
    assert!(bytes > MAX_FRAME_BYTES, "{line}");
    assert!(!text.contains("nnnn"), "the log holds frame content");
    world.finish(s).await;
}

/// A primary TUI is the frontend whose loss ends its instance and cancels
/// every tab's command. A command error larger than a frame in one tab (a
/// workflow file whose parse error quotes a huge line) reaches the TUI cut,
/// and the command waiting in the other tab is still there to be answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_command_error_keeps_a_primary_tui_and_its_other_tabs_command() {
    use awman::command::dispatch::parsed_input;
    use awman::command::instance::{
        InitialTabOpened, InitialTabSpec, OpenTabRequest, SubmitRequest,
    };
    use awman::data::dialog::DialogResponse;
    use awman::data::frontend_protocol::*;
    use awman::data::session::SessionOpenOptions;
    let s = support::sandbox(
        "frontend::oversized_frames::an_oversized_command_error_keeps_a_primary_tui_and_its_other_tabs_command",
    );
    let api = crate::daemon::support::Api::start(&s).await;
    let socket = OwnerSocket::serve(&s, &api);
    let env = support::env_snapshot(&s);
    let repo = awman_test_support::fixtures::RepoBuilder::new(&s, "project")
        .file(
            "huge.toml",
            &format!("title = {}\n", "x".repeat(MAX_FRAME_BYTES + 1)),
        )
        .init();
    let options = || SessionOpenOptions {
        env: Some(env.clone()),
        ..Default::default()
    };
    let hello = Hello {
        role: FrontendRole::Primary,
        view: None,
        cwd: repo.path().to_path_buf(),
        env: env.to_hello_env(),
        ..crate::squad::resident::hello()
    };
    let tui = RemoteInstanceBackend::connect(RemoteOpen {
        address: socket.address.clone(),
        pid: std::process::id(),
        hello,
        create: true,
        instance_id: None,
        catalogue: CommandCatalogue::get(),
        env: env.clone(),
        present_engine_tabs: false,
    })
    .await
    .unwrap();
    let session = Session::open_at_git_root(
        repo.path().to_path_buf(),
        repo.path().to_path_buf(),
        options(),
    )
    .unwrap();
    let InitialTabOpened::Normal { tab: waiting } = tui.open_initial(InitialTabSpec::Session {
        session,
        fatal_startup_error: true,
        pty_size: (80, 24),
    }) else {
        panic!("the first tab did not open")
    };
    let failing = tui
        .open_tab(OpenTabRequest {
            dir: repo.path().to_path_buf(),
            options: options(),
            pty_size: (80, 24),
        })
        .unwrap();
    let submit = |tab: &awman::command::instance::OpenedTab, command: &str| {
        tui.submit(SubmitRequest {
            lease_id: None,
            session_id: tab.session.id(),
            parsed: parsed_input::parse(command, CommandCatalogue::get()).unwrap(),
            feeds: tab.feeds.clone(),
            pty_size: (80, 24),
            viewer: false,
        })
        .unwrap()
    };

    // One tab's command waits on a dialog: it runs until somebody answers.
    let held = submit(&waiting, "config show");
    wait_for_with(
        "the waiting command's dialog",
        DEADLINE,
        || {
            tui.health().expect("the TUI is connected");
            held.feeds.dialog_request_rx.try_recv().ok()
        },
        String::new,
    );

    let failed = submit(&failing, "exec workflow huge.toml");
    let error = wait_for_with(
        "the failing command's result",
        DEADLINE,
        || {
            tui.health()
                .expect("the TUI must keep its engine connection");
            // A question on the way to reading the file is declined.
            while failed.feeds.dialog_request_rx.try_recv().is_ok() {
                let _ = failed
                    .feeds
                    .dialog_response_tx
                    .send(DialogResponse::Dismissed);
            }
            failed.feeds.command_result_rx.try_recv().ok()
        },
        String::new,
    )
    .expect_err("the workflow file does not parse")
    .to_string();
    assert!(
        error.contains("xxxx") && error.ends_with("[truncated]"),
        "{}",
        &error[..error.len().min(400)]
    );
    assert!(error.len() < MAX_FRAME_BYTES / 2, "{} bytes", error.len());

    // The primary was never lost, so its other tab's command still waits,
    // and ends only when its dialog is answered.
    tui.health().expect("the TUI is still connected");
    assert_eq!(tui.reconnects(), 0);
    assert!(held.feeds.command_result_rx.try_recv().is_err());
    held.feeds
        .dialog_response_tx
        .send(DialogResponse::Dismissed)
        .unwrap();
    wait_for_with(
        "the waiting command to finish once answered",
        DEADLINE,
        || {
            tui.health().expect("the TUI is still connected");
            held.feeds.command_result_rx.try_recv().ok()
        },
        String::new,
    )
    .expect("the answered command succeeds");

    let _ = tui.quit();
    drop((held, failed, waiting, failing, tui));
    socket.stop().await;
    api.shutdown().await;
    s.finish();
}
