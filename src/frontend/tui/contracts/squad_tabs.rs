//! The Squad pseudo-project's tab group through the real key handler, tick
//! and renderer (WI 0180). The TUI's own instance is the builtin backend;
//! the Squad connection is the production remote reducer in
//! present-every-engine-tab mode, fed engine frames by
//! [`EngineTabHarness`] in place of a daemon socket. Only the task gateway
//! is a double. Private state; no daemon, host agent or network.
use super::*;
use crate::command::commands::squad::gateway::{CreateTask, DaemonStatus, TaskGateway, UpdateTask};
use crate::command::instance::remote::harness::{engine_tab, resident_snapshot, EngineTabHarness};
use crate::data::frontend_protocol::{DetachReasonWire, EngineFrame, FrontendFrame, TabKindWire};
use crate::data::fs::task_store::{Run, Task, TaskStatus};
use crate::data::ids::{RunId, TabId, TaskId};
use crate::data::instance_snapshot::{
    InstanceDelta, RunEndWire, SquadEntryStatus, TabClosingWire, TabSnapshot,
};
use crate::data::squad_tabs::{SquadRunTab, SquadTabSetWire};
use crate::frontend::tui::squad_project::{SquadConnector, SquadLink, DASHBOARD_CLOSE_REFUSAL};
use crate::frontend::tui::tabs::TabHost;
use std::sync::Mutex;
use std::time::Duration;

const DASHBOARD_REFUSAL: &str = "The Squad dashboard cannot be closed.";

struct Gateway {
    task: Task,
}

#[async_trait::async_trait]
impl TaskGateway for Gateway {
    async fn get(&self, _: &str) -> Result<Task, CommandError> {
        Ok(self.task.clone())
    }
    async fn list(&self) -> Result<Vec<Task>, CommandError> {
        Ok(vec![self.task.clone()])
    }
    async fn runs(&self, _: &str, _: usize) -> Result<Vec<Run>, CommandError> {
        Ok(Vec::new())
    }
    async fn create(&self, _: CreateTask) -> Result<Task, CommandError> {
        Err(CommandError::Other("not in this fixture".into()))
    }
    async fn update(&self, _: &str, _: UpdateTask) -> Result<Task, CommandError> {
        Err(CommandError::Other("not in this fixture".into()))
    }
    async fn set_status(&self, _: &str, _: TaskStatus) -> Result<(), CommandError> {
        Err(CommandError::Other("not in this fixture".into()))
    }
    async fn trigger(&self, _: &str) -> Result<(), CommandError> {
        Err(CommandError::Other("not in this fixture".into()))
    }
    async fn cancel(&self, _: &str) -> Result<(), CommandError> {
        panic!("no Squad tab route cancels a task through the gateway")
    }
    async fn delete(&self, _: &str) -> Result<(), CommandError> {
        Err(CommandError::Other("not in this fixture".into()))
    }
    async fn status(&self) -> Result<DaemonStatus, CommandError> {
        Err(CommandError::Other("not in this fixture".into()))
    }
}

/// A running daemon whose resident tab set is the harness.
struct Connector {
    running: bool,
    link: Mutex<Option<SquadLink>>,
}

impl SquadConnector for Connector {
    fn daemon_running(&self) -> bool {
        self.running
    }
    fn connect(&self) -> Result<SquadLink, crate::frontend::tui::squad_project::SquadConnectError> {
        self.link
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| "the daemon went away".to_string().into())
    }
}

struct Fixture {
    sandbox: TestSandbox,
    app: App,
    engine: EngineTabHarness,
    dashboard_tab: TabId,
    cwd: std::path::PathBuf,
}

fn task() -> Task {
    serde_json::from_value(serde_json::json!({
        "id": TaskId::new(), "name": "nightly", "description": "Nightly upkeep",
        "repo_scope": "/nonexistent-squad-tabs-fixture", "mount_scope": "directory",
        "overlays": [], "interval_secs": 3600, "status": "active",
        "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now()
    }))
    .unwrap()
}

impl Fixture {
    fn new(id: &'static str) -> Self {
        let sandbox = TestSandbox::for_test(TestCase::component(id));
        let mut app = app(&sandbox);
        let cwd = sandbox.work().join("squad-run");
        std::fs::create_dir_all(&cwd).unwrap();
        let env = app.active_tab().session.env().clone();
        let engine = EngineTabHarness::new(env, &cwd);
        let link = SquadLink {
            backend: engine.backend(),
            gateway: Arc::new(Gateway { task: task() }),
        };
        app.squad.set_connector(Arc::new(Connector {
            running: true,
            link: Mutex::new(Some(link)),
        }));
        Self {
            sandbox,
            app,
            engine,
            dashboard_tab: TabId::new(),
            cwd,
        }
    }

    fn tick_until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
        let app = &mut self.app;
        awman_test_support::wait_for(what, Duration::from_secs(10), || {
            app.tick_all_tabs();
            done(app).then_some(())
        });
    }

    /// Select Squad from the sidebar (Ctrl-P, down to Squad, Enter) and
    /// wait for the daemon connection.
    fn select_squad(&mut self) {
        press(&mut self.app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        let squad_row = self.app.projects.projection.entries.len() + 1;
        while self.app.projects.highlight != Some(squad_row) {
            press(&mut self.app, KeyCode::Down, KeyModifiers::NONE);
        }
        press(&mut self.app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(self.app.squad_selected());
        self.tick_until("the Squad connection", |app| {
            app.squad.status == SquadEntryStatus::Connected
        });
    }

    fn dashboard_snapshot(&self) -> TabSnapshot {
        let mut tab = engine_tab(
            &self.cwd,
            self.dashboard_tab.clone(),
            TabKindWire::Dashboard,
            "squad",
        );
        tab.closable = false;
        tab.close_refusal = Some(DASHBOARD_REFUSAL.into());
        tab
    }

    fn run_tab(&self, name: &str) -> TabSnapshot {
        engine_tab(&self.cwd, TabId::new(), TabKindWire::Normal, name)
    }

    fn set(&self, revision: u64, runs: &[&TabSnapshot]) -> SquadTabSetWire {
        SquadTabSetWire {
            revision,
            dashboard_tab: self.dashboard_tab.clone(),
            runs: runs
                .iter()
                .map(|tab| SquadRunTab {
                    task_id: TaskId::new(),
                    task_name: tab.label.text.clone(),
                    run_id: RunId::new(),
                    tab_id: tab.tab_id.clone(),
                    session_id: tab.session.session_id,
                })
                .collect(),
            dashboard_revision: revision,
        }
    }

    /// The daemon's welcome: the dashboard plus `runs`, in order.
    fn welcome(&mut self, runs: &[&TabSnapshot]) {
        let mut tabs = vec![self.dashboard_snapshot()];
        tabs.extend(runs.iter().map(|tab| (*tab).clone()));
        let set = self.set(1, runs);
        self.engine.welcome(resident_snapshot(tabs, Some(set)));
        let expected = runs.len();
        self.tick_until("the restored task tabs", |app| {
            app.tabs
                .iter()
                .filter(|tab| tab.host == TabHost::Shared)
                .count()
                == expected
        });
    }

    fn labels(&self) -> Vec<String> {
        self.app
            .visible_tab_indices()
            .into_iter()
            .map(|index| self.app.tabs[index].project_name(u16::MAX))
            .collect()
    }

    fn shared_index(&self, label: &str) -> usize {
        self.app
            .tabs
            .iter()
            .position(|tab| tab.host == TabHost::Shared && tab.project_name(u16::MAX) == label)
            .unwrap_or_else(|| panic!("no task tab {label}"))
    }

    fn finish(self) {
        drop(self.app);
        drop(self.engine);
        self.sandbox.finish();
    }
}

/// Selecting Squad shows the dashboard first, then one tab per running
/// task, restored with its live state and history; a task tab the daemon
/// opens later appears in the background without moving focus. The TUI's
/// own (builtin) instance holds none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn squad_shows_the_dashboard_first_and_task_tabs_in_the_background() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::squad_shows_the_dashboard_first_and_task_tabs_in_the_background",
    );
    let own = f.app.tabs.len();
    f.select_squad();
    assert!(f.app.is_dashboard(f.app.active_tab()));
    assert_eq!(f.labels(), ["squad"]);

    let first = f.run_tab("nightly");
    f.welcome(&[&first]);
    assert_eq!(f.labels(), ["squad", "nightly"]);
    assert!(
        f.app.is_dashboard(f.app.active_tab()),
        "restore moved focus"
    );
    // The restored tab carries the run's live state and its history.
    let restored = &f.app.tabs[f.shared_index("nightly")];
    assert!(matches!(
        restored.execution_phase,
        tabs::ExecutionPhase::Running { .. }
    ));
    assert!(restored
        .shared
        .status_log
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.text == "nightly: step one finished"));
    // A builtin TUI keeps its own projects local: no Squad tab is the own
    // instance's.
    assert!(f
        .app
        .tabs
        .iter()
        .filter(|tab| tab.host == TabHost::Shared)
        .all(|tab| f.app.backend.tab_id(&tab.session_id).is_none()));

    // A new run opens in the background.
    let second = f.run_tab("weekly");
    f.engine.delta(InstanceDelta::TabOpened(second.clone()));
    f.engine
        .delta(InstanceDelta::SquadTabSet(f.set(2, &[&first, &second])));
    f.tick_until("the new task tab", |app| {
        app.tabs
            .iter()
            .filter(|tab| tab.host == TabHost::Shared)
            .count()
            == 2
    });
    assert_eq!(f.labels(), ["squad", "nightly", "weekly"]);
    assert!(
        f.app.is_dashboard(f.app.active_tab()),
        "a new tab took focus"
    );
    let screen = draw(&mut f.app, 140, 40);
    assert!(
        screen.contains("nightly") && screen.contains("weekly"),
        "{screen}"
    );

    // Leaving Squad shows the user's own tabs again, untouched.
    press(&mut f.app, KeyCode::Char('p'), KeyModifiers::CONTROL);
    press(&mut f.app, KeyCode::Char('p'), KeyModifiers::CONTROL);
    press(&mut f.app, KeyCode::Enter, KeyModifiers::NONE);
    f.tick_until("the own project", |app| !app.squad_selected());
    assert_eq!(f.app.visible_tab_indices().len(), own);
    assert!(!f.app.outside_projects(f.app.active_tab()));
    f.finish();
}

/// Every close route refuses the dashboard with its reason; nothing is sent
/// to the daemon and the tab stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_dashboard_refuses_to_close_with_its_reason() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::the_dashboard_refuses_to_close_with_its_reason",
    );
    f.select_squad();
    f.welcome(&[]);
    let tabs = f.app.tabs.len();
    // Ctrl-C: the refusal, and the quit dialog in place of close-tab.
    press(&mut f.app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(f.app.status_bar.text, DASHBOARD_REFUSAL);
    assert!(matches!(f.app.active_dialog, Some(Dialog::QuitConfirm)));
    let screen = draw(&mut f.app, 140, 40);
    assert!(screen.contains(DASHBOARD_REFUSAL), "{screen}");
    press(&mut f.app, KeyCode::Esc, KeyModifiers::NONE);
    // The direct route every other path ends in.
    f.app.close_active_tab();
    assert_eq!(f.app.tabs.len(), tabs);
    assert!(f.app.is_dashboard(f.app.active_tab()));
    assert!(!f.app.should_quit);
    assert!(!f
        .engine
        .sent()
        .iter()
        .any(|frame| matches!(frame, FrontendFrame::CloseTab { .. })));
    assert_eq!(DASHBOARD_CLOSE_REFUSAL, DASHBOARD_REFUSAL);
    f.finish();
}

/// A finished run's close grace is the engine's countdown, shown like the
/// yolo countdown: it follows the engine's ticks, Esc hides it in this TUI,
/// and the engine's close removes the tab and returns to the dashboard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_close_countdown_follows_the_engine_and_its_close_removes_the_tab() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::the_close_countdown_follows_the_engine_and_its_close_removes_the_tab",
    );
    f.select_squad();
    let run = f.run_tab("nightly");
    f.welcome(&[&run]);
    f.app.active_tab = f.shared_index("nightly");
    let closing = |remaining_secs, generation| InstanceDelta::TabClosing {
        tab_id: run.tab_id.clone(),
        closing: Some(TabClosingWire {
            reason: RunEndWire::Completed,
            remaining_secs,
            generation,
        }),
    };
    f.engine.delta(closing(30, 1));
    f.tick_until("the countdown", |app| {
        matches!(&app.active_dialog, Some(Dialog::TabClosing(state)) if state.remaining_secs == 30)
    });
    assert!(draw(&mut f.app, 140, 40).contains("Closing in 30s"));
    press(&mut f.app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(matches!(&f.app.active_dialog, Some(Dialog::TabClosing(_))));
    f.engine.delta(closing(29, 1));
    f.tick_until("the engine's tick", |app| {
        matches!(&app.active_dialog, Some(Dialog::TabClosing(state)) if state.remaining_secs == 29)
    });
    // Esc hides this generation here; the engine keeps counting.
    press(&mut f.app, KeyCode::Esc, KeyModifiers::NONE);
    f.engine.delta(closing(28, 1));
    f.app.tick_all_tabs();
    f.app.tick_all_tabs();
    assert!(f.app.active_dialog.is_none());
    assert!(f.engine.sent().iter().all(|frame| !matches!(
        frame,
        FrontendFrame::CloseTab { .. } | FrontendFrame::Cancel { .. }
    )));
    // The engine closes the tab at zero.
    f.engine.delta(InstanceDelta::TabClosed {
        tab_id: run.tab_id.clone(),
    });
    f.tick_until("the closed tab", |app| {
        app.tabs.iter().all(|tab| tab.host != TabHost::Shared)
    });
    assert!(f.app.is_dashboard(f.app.active_tab()));
    assert!(!f.app.should_quit);
    f.finish();
}

/// Closing a running task's tab goes through the ordinary close flow and
/// asks the daemon to close it, which kills the run. Quitting this TUI
/// never does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_running_task_tab_kills_it_and_quitting_does_not() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::closing_a_running_task_tab_kills_it_and_quitting_does_not",
    );
    f.select_squad();
    let first = f.run_tab("nightly");
    let second = f.run_tab("weekly");
    f.welcome(&[&first, &second]);
    f.engine.sent();
    // Ctrl-D moves to the first task tab, as between any tabs.
    press(&mut f.app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(f.app.active_tab().project_name(u16::MAX), "nightly");
    press(&mut f.app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(f.app.active_dialog, Some(Dialog::CloseTabConfirm)));
    press(&mut f.app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(!f.app.should_quit);
    assert_eq!(f.labels(), ["squad", "weekly"]);
    let sent = f.engine.sent();
    assert!(
        sent.iter().any(
            |frame| matches!(frame, FrontendFrame::CloseTab { tab_id } if *tab_id == first.tab_id)
        ),
        "{sent:?}"
    );
    // Dropping the remaining task view (quit) cancels nothing.
    let weekly = f.shared_index("weekly");
    f.app.tabs.remove(weekly);
    assert!(f.engine.sent().iter().all(|frame| !matches!(
        frame,
        FrontendFrame::Cancel { .. } | FrontendFrame::CloseTab { .. }
    )));
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_join_between_slots_can_cancel_or_close_the_running_workflow() {
    let mut f = Fixture::new("frontend::tui::contracts::squad_tabs::late_join_between_slots_can_cancel_or_close_the_running_workflow");
    f.select_squad();
    let mut first = f.run_tab("nightly");
    first.workflow = Some(Default::default());
    let mut second = f.run_tab("weekly");
    second.workflow = Some(Default::default());
    f.welcome(&[&first, &second]);
    f.app.active_tab = f.shared_index("nightly");
    f.app.tick_all_tabs();
    assert!(f.app.active_tab().container_slots.is_empty());
    assert!(f.app.active_tab().dialog_request_rx.is_some());
    assert!(f.app.active_tab().engine_tx.is_some());
    press(&mut f.app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        f.app.active_dialog,
        Some(Dialog::WorkflowCancelConfirm)
    ));
    press(&mut f.app, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(f.engine.sent().iter().any(|frame| matches!(frame,
        FrontendFrame::Cancel { tab_id, .. } if *tab_id == first.tab_id
    )));
    f.app.active_tab = f.shared_index("weekly");
    press(&mut f.app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        f.app.active_dialog,
        Some(Dialog::WorkflowCancelConfirm)
    ));
    press(&mut f.app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(f.engine.sent().iter().any(|frame| matches!(frame,
        FrontendFrame::CloseTab { tab_id } if *tab_id == second.tab_id
    )));
    assert!(f.app.active_dialog.is_none());
    assert!(!f.app.should_quit);
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_closing_a_task_tab_retires_its_local_confirmation() {
    let mut f = Fixture::new("frontend::tui::contracts::squad_tabs::engine_closing_a_task_tab_retires_its_local_confirmation");
    f.select_squad();
    let mut run = f.run_tab("nightly");
    run.workflow = Some(Default::default());
    f.welcome(&[&run]);
    f.app.active_tab = f.shared_index("nightly");
    press(&mut f.app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(
        f.app.active_dialog,
        Some(Dialog::WorkflowCancelConfirm)
    ));
    f.engine
        .delta(InstanceDelta::TabClosed { tab_id: run.tab_id });
    f.tick_until("engine removed the focused tab", |app| {
        app.is_dashboard(app.active_tab())
    });
    assert!(f.app.active_dialog.is_none());
    assert!(!f.app.command_dialog_active);
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn returning_to_squad_restores_focus_and_projects_attention() {
    let mut f = Fixture::new("frontend::tui::contracts::squad_tabs::returning_to_squad_restores_focus_and_projects_attention");
    f.select_squad();
    let first = f.run_tab("nightly");
    let second = f.run_tab("weekly");
    f.welcome(&[&first, &second]);
    assert!(
        !f.app.remote_view.pending_requests().any(|request| matches!(
            request,
            crate::data::frontend_protocol::UiRequest::OpenTab { .. }
        ))
    );
    assert!(f
        .app
        .tabs
        .iter()
        .filter(|tab| f.app.outside_projects(tab))
        .all(|tab| !f.app.remote_view.reports_session(tab.session_id)));
    f.app.active_tab = f.shared_index("weekly");
    let session = f.app.active_tab().session_id;
    // An ordinary-project update must not select a different task tab.
    f.app.projects.projection.selected = Some(crate::data::project::ProjectId::new());
    f.app.refresh_project_projection();
    assert_eq!(f.app.active_tab().session_id, session);
    f.app.active_tab_mut().stuck = true;
    f.app.refresh_project_projection();
    assert_eq!(f.app.projects.projection.squad.attention, 1);
    assert_eq!(
        f.app.projects.projection.squad.last_tab,
        Some(second.tab_id.clone())
    );
    assert_eq!(f.app.projects.projection.squad.tabs.len(), 3);
    assert!(draw(&mut f.app, 140, 40).contains('!'));
    f.app.click_strip_target(0);
    f.tick_until("previous project", |app| {
        !app.squad_selected() && !app.projects.busy()
    });
    f.select_squad();
    assert_eq!(f.app.active_tab().session_id, session);
    f.app.click_strip_target(0);
    f.tick_until("previous project again", |app| {
        !app.squad_selected() && !app.projects.busy()
    });
    f.engine.delta(InstanceDelta::TabClosed {
        tab_id: second.tab_id,
    });
    f.tick_until("task removed", |app| {
        app.tabs.iter().all(|tab| tab.session_id != session)
    });
    f.select_squad();
    assert!(f.app.is_dashboard(f.app.active_tab()));
    f.finish();
}

/// A late history response and a replacement task cannot change the modal's owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_stays_pinned_when_selection_or_task_identity_changes() {
    let mut f = Fixture::new("frontend::tui::contracts::squad_tabs::history_stays_pinned_when_selection_or_task_identity_changes");
    f.select_squad();
    f.app.squad.dashboard.stop_poll();
    let first = task();
    let mut second = task();
    second.name = "weekly".into();
    let make_run = |task: &Task| -> Run {
        serde_json::from_value(serde_json::json!({
            "id": RunId::new(), "task_id": task.id, "status": "running",
            "started_at": chrono::Utc::now(),
        }))
        .unwrap()
    };
    let first_run = make_run(&first);
    let second_run = make_run(&second);
    {
        let mut snapshot = f.app.squad.dashboard.snapshot.lock().unwrap();
        snapshot.tasks = vec![first.clone(), second.clone()];
        snapshot.runs = vec![first_run];
        snapshot.runs_task = Some(first.id);
        snapshot.loaded = true;
    }
    f.app.squad.dashboard.selected = 1;
    press(&mut f.app, KeyCode::Char('h'), KeyModifiers::NONE);
    let Some(Dialog::SquadTaskHistory(history)) = &f.app.active_dialog else {
        panic!("history was not opened");
    };
    assert_eq!(history.task_id, second.id);
    assert!(history.runs.is_empty());
    assert!(!history.loaded);
    {
        let mut snapshot = f.app.squad.dashboard.snapshot.lock().unwrap();
        snapshot.runs = vec![second_run.clone()];
        snapshot.runs_task = Some(second.id.clone());
    }
    f.app.tick_all_tabs();
    let Some(Dialog::SquadTaskHistory(history)) = &f.app.active_dialog else {
        panic!("history closed")
    };
    assert!(history.loaded);
    assert_eq!(history.runs[0].id, second_run.id);
    let mut replacement = task();
    replacement.name = second.name.clone();
    {
        let mut snapshot = f.app.squad.dashboard.snapshot.lock().unwrap();
        snapshot.tasks[1] = replacement.clone();
        snapshot.runs = vec![make_run(&replacement)];
        snapshot.runs_task = Some(replacement.id);
    }
    f.app.tick_all_tabs();
    let Some(Dialog::SquadTaskHistory(history)) = &f.app.active_dialog else {
        panic!("history closed")
    };
    assert_eq!(history.task_id, second.id);
    assert_eq!(history.runs[0].id, second_run.id);
    f.finish();
}

/// Ctrl-T anywhere in the Squad group starts the same new-task interview
/// in the dashboard as `n` on its grid.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_t_in_squad_starts_a_task_like_n() {
    let mut commands = Vec::new();
    for (case, key, modifiers) in [
        ("n", KeyCode::Char('n'), KeyModifiers::NONE),
        ("ctrl_t", KeyCode::Char('t'), KeyModifiers::CONTROL),
    ] {
        let id: &'static str = Box::leak(
            format!("frontend::tui::contracts::squad_tabs::ctrl_t_in_squad_starts_a_task_like_n::{case}")
                .into_boxed_str(),
        );
        let mut f = Fixture::new(id);
        f.select_squad();
        let run = f.run_tab("nightly");
        f.welcome(&[&run]);
        if case == "ctrl_t" {
            // From a task tab: the interview still runs in the dashboard.
            f.app.active_tab = f.shared_index("nightly");
        }
        press(&mut f.app, key, modifiers);
        assert!(f.app.is_dashboard(f.app.active_tab()), "{case}");
        f.tick_until("the interview command", |app| {
            !matches!(app.active_tab().execution_phase, tabs::ExecutionPhase::Idle)
        });
        assert!(
            !matches!(&f.app.active_dialog, Some(Dialog::TextInput { title, .. }) if title == dialogs::NEW_TAB_DIALOG_TITLE),
            "{case}: the New Tab dialog opened"
        );
        let command = match &f.app.active_tab().execution_phase {
            tabs::ExecutionPhase::Running { command } => command.clone(),
            other => panic!(
                "{case}: nothing started: {other:?}; status: {}",
                f.app.status_bar.text
            ),
        };
        commands.push(command);
        f.app.active_tab().shared.command_cancel.cancel();
        f.finish();
    }
    assert_eq!(commands[0], commands[1]);
    assert!(commands[0].starts_with("squad add"), "{}", commands[0]);
}

/// Bare `awman squad` starts the TUI with Squad selected (the same entry
/// `tui::run` takes for `InitialTab::SelectSquad`): no confirmation when
/// the daemon runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_awman_squad_selects_squad() {
    let mut f =
        Fixture::new("frontend::tui::contracts::squad_tabs::bare_awman_squad_selects_squad");
    f.app.enter_squad_project(false);
    assert!(f.app.squad_selected());
    assert!(f.app.active_dialog.is_none());
    assert!(f.app.is_dashboard(f.app.active_tab()));
    f.tick_until("the Squad connection", |app| {
        app.squad.status == SquadEntryStatus::Connected
    });
    f.finish();
}

/// At start-up the TUI connects in the background only to a daemon that
/// already runs; with none it records that and asks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_discovery_connects_quietly_and_never_starts_a_daemon() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::startup_discovery_connects_quietly_and_never_starts_a_daemon",
    );
    let own_active = f.app.active_tab;
    f.app.discover_squad();
    f.tick_until("the Squad connection", |app| {
        app.squad.status == SquadEntryStatus::Connected
    });
    assert!(!f.app.squad_selected());
    assert_eq!(f.app.active_tab, own_active);
    let run = f.run_tab("nightly");
    f.welcome(&[&run]);
    // Restored tabs wait in the Squad group; the own project shows none.
    assert!(f
        .app
        .visible_tab_indices()
        .iter()
        .all(|index| !f.app.outside_projects(&f.app.tabs[*index])));
    f.finish();

    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::squad_tabs::startup_discovery_without_a_daemon",
    ));
    let mut app = app(&s);
    app.squad.set_connector(Arc::new(Connector {
        running: false,
        link: Mutex::new(None),
    }));
    app.discover_squad();
    assert_eq!(app.squad.status, SquadEntryStatus::DaemonNotRunning);
    assert!(app.active_dialog.is_none());
    assert!(app.tabs.iter().all(|tab| !app.is_dashboard(tab)));
    drop(app);
    s.finish();
}

/// Losing the daemon drops the task tabs (they must not look live), keeps
/// the dashboard and the user's own tabs, shows no fatal dialog, and
/// schedules a reconnect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losing_the_daemon_drops_task_tabs_and_keeps_the_tui() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::losing_the_daemon_drops_task_tabs_and_keeps_the_tui",
    );
    f.select_squad();
    let run = f.run_tab("nightly");
    f.welcome(&[&run]);
    f.app.active_tab = f.shared_index("nightly");
    let retired = f.app.squad.dashboard.snapshot.clone();
    f.engine
        .frame(EngineFrame::Detach(DetachReasonWire::InstanceEnded));
    f.tick_until("the dropped task tabs", |app| {
        app.tabs.iter().all(|tab| tab.host != TabHost::Shared)
    });
    assert!(matches!(
        f.app.squad.status,
        SquadEntryStatus::Disconnected { .. }
    ));
    assert!(f.app.is_dashboard(f.app.active_tab()));
    assert!(!f.app.should_quit);
    assert!(!matches!(
        f.app.active_dialog,
        Some(Dialog::FatalError { .. })
    ));
    assert!(f.app.project_tab_count() >= 1);
    retired.lock().unwrap().error = None;
    assert!(f
        .app
        .squad
        .dashboard
        .snapshot
        .lock()
        .unwrap()
        .error
        .is_some());
    f.finish();
}

/// Removed routes stay removed: Ctrl-S in the New Tab dialog opens no
/// Squad tab, the dashboard has no attach key, and a task tab has no
/// dashboard controls or command box.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_squad_routes_stay_removed() {
    let mut f =
        Fixture::new("frontend::tui::contracts::squad_tabs::removed_squad_routes_stay_removed");
    // Ctrl-S in the New Tab dialog.
    press(&mut f.app, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(
        matches!(&f.app.active_dialog, Some(Dialog::TextInput { title, .. }) if title == dialogs::NEW_TAB_DIALOG_TITLE)
    );
    press(&mut f.app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert!(!f.app.squad_selected());
    assert!(f.app.tabs.iter().all(|tab| !f.app.is_dashboard(tab)));
    assert!(!draw(&mut f.app, 140, 40).contains("open squad"));
    press(&mut f.app, KeyCode::Esc, KeyModifiers::NONE);

    // `a` on the dashboard attaches to nothing.
    f.select_squad();
    let run = f.run_tab("nightly");
    f.welcome(&[&run]);
    let screen = draw(&mut f.app, 160, 40);
    assert!(!screen.contains("a attach"), "{screen}");
    press(&mut f.app, KeyCode::Char('a'), KeyModifiers::NONE);
    assert!(matches!(
        f.app.active_tab().execution_phase,
        tabs::ExecutionPhase::Idle
    ));
    assert_eq!(f.labels(), ["squad", "nightly"]);

    // A task tab is an ordinary tab: no grid hints, an inactive command
    // box, and dashboard keys type into nothing.
    f.app.active_tab = f.shared_index("nightly");
    f.app.tick_all_tabs();
    let screen = draw(&mut f.app, 160, 40);
    assert!(!screen.contains("enter detail"), "{screen}");
    assert!(screen.contains("command (inactive)"), "{screen}");
    press(&mut f.app, KeyCode::Char('n'), KeyModifiers::NONE);
    press(&mut f.app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(f.app.tabs.iter().all(|tab| {
        !f.app.is_dashboard(tab) || matches!(tab.execution_phase, tabs::ExecutionPhase::Idle)
    }));
    assert!(f
        .engine
        .sent()
        .iter()
        .all(|frame| !matches!(frame, FrontendFrame::Submit { .. })));
    f.finish();
}

/// A left click on the strip's Squad slot selects Squad (compact strip), and
/// a click on a project slot in the expanded strip returns to it; both go
/// through the same selection as the keyboard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clicking_the_strip_selects_squad_and_projects() {
    let mut f = Fixture::new(
        "frontend::tui::contracts::squad_tabs::clicking_the_strip_selects_squad_and_projects",
    );
    let click = |app: &mut App, row: u16| {
        mouse_handler::handle_mouse_event_in(
            app,
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 1,
                row,
                modifiers: KeyModifiers::NONE,
            },
            (100, 30),
        );
    };
    // Compact strip: Squad is pinned to the bottom slot.
    click(&mut f.app, 28);
    assert!(f.app.squad_selected());
    f.tick_until("the Squad connection", |app| {
        app.squad.status == SquadEntryStatus::Connected
    });
    assert!(f.app.is_dashboard(f.app.active_tab()));
    // Expanded strip: the first project slot sits right below the header.
    press(&mut f.app, KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert!(f.app.projects.highlight.is_some());
    click(&mut f.app, 4);
    f.tick_until("the own project", |app| !app.squad_selected());
    assert!(!f.app.outside_projects(f.app.active_tab()));
    f.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missed_state_revision_discards_the_live_squad_views() {
    let mut f = Fixture::new("frontend::tui::contracts::squad_tabs::a_missed_state_revision_discards_the_live_squad_views");
    f.select_squad();
    let run = f.run_tab("nightly");
    f.welcome(&[&run]);
    // Revision 1 was never delivered. A close for the old projection cannot
    // be applied as if it were the next authoritative state.
    f.engine.frame(EngineFrame::SequencedDelta {
        state_seq: 2,
        delta: InstanceDelta::TabClosed {
            tab_id: run.tab_id.clone(),
        },
    });
    f.tick_until("the invalidated subscription", |app| {
        matches!(app.squad.status, SquadEntryStatus::Disconnected { .. })
    });
    assert!(f.app.tabs.iter().all(|tab| tab.host != TabHost::Shared));
    assert!(!f.app.should_quit);
    f.finish();
}
