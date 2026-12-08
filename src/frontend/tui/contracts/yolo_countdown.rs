//! The yolo countdown modal belongs to the agent on screen. It is modal (the
//! agent beneath takes no input while it is up), Esc and Ctrl-W cancel that
//! agent's countdown and nobody else's, a cancelled countdown stays closed
//! until Layer 2 ends it or starts a new one, and Ctrl-S always switches the
//! agent on screen, the modal following the newly focused agent's countdown.
//!
//! Each journey feeds the `ContainerSlotEvent`s both backends publish (the
//! local engine frontend directly, the daemon viewer from its deltas) through
//! the tab's own event application, then drives the real key handler and
//! per-tick refresh.
use super::*;
use crate::command::instance::feeds::{ContainerSlotEvent, ContainerSlotIo, YoloState};
use crate::data::launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata};
use crate::engine::workflow::EngineRequest;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::UnboundedReceiver;

/// One parallel agent's window as the test sees it from outside: its launch,
/// the engine's cancel flag for its countdown, and what reached its PTY.
struct Agent {
    step: &'static str,
    launch_id: LaunchId,
    cancel: Arc<AtomicBool>,
    input: UnboundedReceiver<Vec<u8>>,
}

impl Agent {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
    fn typed(&mut self) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| self.input.try_recv().ok()).collect()
    }
}

fn apply(app: &mut App, events: impl IntoIterator<Item = ContainerSlotEvent>) {
    let lifecycle = app.active_tab().shared.container.clone();
    for event in events {
        lifecycle.push(event);
    }
    app.active_tab_mut().drain_container_slot_events();
}

/// A running workflow tab showing parallel `build` (focused) and `lint`,
/// maximized; with or without a sequential backbone stashed behind them.
fn group(app: &mut App, backbone: bool) -> [Agent; 2] {
    let tab = app.active_tab_mut();
    tab.execution_phase = tabs::ExecutionPhase::Running {
        command: "exec workflow".into(),
    };
    if backbone {
        let launch_id = tab.shared.container.launch_id();
        tab.start_container(LaunchMetadata::unknown(launch_id), String::new(), 80, 24);
    }
    tab.container_window_state = tabs::ContainerWindowState::Maximized;
    apply(app, [ContainerSlotEvent::GroupStarted]);
    let agents = ["build", "lint"].map(|step| {
        let launch = LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step(step));
        let launch_id = launch.launch_id;
        let (_output, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, input) = tokio::sync::mpsc::unbounded_channel();
        let (resize_tx, _resize_rx) = tokio::sync::mpsc::unbounded_channel();
        apply(
            app,
            [ContainerSlotEvent::Launched {
                launch,
                io: Some(ContainerSlotIo {
                    stdout_rx: stdout_rx.into(),
                    stdin_tx,
                    resize_tx,
                }),
            }],
        );
        Agent {
            step,
            launch_id,
            cancel: Arc::new(AtomicBool::new(false)),
            input,
        }
    });
    assert_eq!(app.active_tab().dormant_slots.len(), usize::from(backbone));
    assert_eq!(app.active_tab().focused_slot().unwrap().step_name, "build");
    agents
}

/// Layer 2 starts `agent`'s countdown.
fn start_countdown(app: &mut App, agent: &Agent, remaining_secs: u64) {
    agent.cancel.store(false, Ordering::SeqCst);
    apply(
        app,
        [
            ContainerSlotEvent::YoloStarted {
                step_name: agent.step.into(),
                launch_id: agent.launch_id,
                cancel_flag: agent.cancel.clone(),
            },
            ContainerSlotEvent::YoloTick {
                step_name: agent.step.into(),
                launch_id: agent.launch_id,
                remaining_secs,
            },
        ],
    );
}

/// A tick of `agent`'s countdown already in flight when the user acted.
fn tick_countdown(app: &mut App, agent: &Agent, remaining_secs: u64) {
    apply(
        app,
        [ContainerSlotEvent::YoloTick {
            step_name: agent.step.into(),
            launch_id: agent.launch_id,
            remaining_secs,
        }],
    );
}

/// Layer 2 ends `agent`'s countdown (expired, cancelled, recovered).
fn end_countdown(app: &mut App, agent: &Agent) {
    apply(
        app,
        [ContainerSlotEvent::YoloFinished {
            step_name: agent.step.into(),
            launch_id: agent.launch_id,
        }],
    );
}

/// The step the countdown modal is up for, after one UI tick.
fn modal_after_tick(app: &mut App) -> Option<String> {
    app.tick_all_tabs();
    modal(app)
}

fn modal(app: &App) -> Option<String> {
    match &app.active_dialog {
        Some(Dialog::WorkflowYoloCountdown(state)) => Some(state.step_name.clone()),
        _ => None,
    }
}

fn sequential_cancelled(app: &App) -> bool {
    app.active_tab()
        .shared
        .yolo_cancel_flag
        .load(Ordering::SeqCst)
}

async fn esc_cancels_only_the_on_screen_agents_countdown(id: &'static str, backbone: bool) {
    let s = TestSandbox::for_test(TestCase::component(id));
    let mut app = app(&s);
    let [build, lint] = group(&mut app, backbone);
    start_countdown(&mut app, &build, 7);
    start_countdown(&mut app, &lint, 5);
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));

    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        build.cancelled(),
        "Esc cancels the on-screen agent's countdown"
    );
    assert!(
        !lint.cancelled(),
        "a background agent's countdown is untouched"
    );
    assert!(
        !sequential_cancelled(&app),
        "the sequential countdown is untouched"
    );
    assert_eq!(modal(&app), None);
    // Ticks already in flight do not bring the dismissed countdown back.
    tick_countdown(&mut app, &build, 6);
    assert_eq!(modal_after_tick(&mut app), None);
    end_countdown(&mut app, &build);
    assert_eq!(modal_after_tick(&mut app), None);
    // A new countdown (a new `done`) shows again.
    start_countdown(&mut app, &build, 30);
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    drop(app);
    s.finish();
}

#[tokio::test]
async fn esc_cancels_only_the_on_screen_agents_countdown_with_a_backbone() {
    esc_cancels_only_the_on_screen_agents_countdown(
        "frontend::tui::contracts::yolo_countdown::esc_cancels_only_the_on_screen_agents_countdown_with_a_backbone",
        true,
    )
    .await;
}

/// The daemon's step-only groups (and a backbone retired mid-group) have no
/// dormant backbone; the on-screen agent still owns the modal.
#[tokio::test]
async fn esc_cancels_only_the_on_screen_agents_countdown_without_a_backbone() {
    esc_cancels_only_the_on_screen_agents_countdown(
        "frontend::tui::contracts::yolo_countdown::esc_cancels_only_the_on_screen_agents_countdown_without_a_backbone",
        false,
    )
    .await;
}

#[tokio::test]
async fn the_countdown_modal_swallows_other_keys_and_stays_up() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::yolo_countdown::the_countdown_modal_swallows_other_keys_and_stays_up",
    ));
    let mut app = app(&s);
    let [mut build, lint] = group(&mut app, true);
    start_countdown(&mut app, &build, 7);
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    for (key, modifiers) in [
        (KeyCode::Char('x'), KeyModifiers::NONE),
        (KeyCode::Char('X'), KeyModifiers::SHIFT),
        (KeyCode::Enter, KeyModifiers::NONE),
        (KeyCode::Backspace, KeyModifiers::NONE),
        (KeyCode::Tab, KeyModifiers::NONE),
        (KeyCode::Up, KeyModifiers::NONE),
        (KeyCode::Char('x'), KeyModifiers::CONTROL),
    ] {
        press(&mut app, key, modifiers);
        assert_eq!(
            modal(&app).as_deref(),
            Some("build"),
            "{key:?} closed the modal"
        );
    }
    assert!(build.typed().is_empty(), "the agent beneath took input");
    assert!(!build.cancelled() && !lint.cancelled() && !sequential_cancelled(&app));
    drop(app);
    s.finish();
}

#[tokio::test]
async fn ctrl_w_on_the_countdown_cancels_it_and_opens_that_agents_board() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::yolo_countdown::ctrl_w_on_the_countdown_cancels_it_and_opens_that_agents_board",
    ));
    let mut app = app(&s);
    let [build, lint] = group(&mut app, false);
    let (requests, mut engine) = tokio::sync::mpsc::unbounded_channel();
    app.active_tab_mut().engine_tx = Some(requests);
    start_countdown(&mut app, &build, 7);
    start_countdown(&mut app, &lint, 5);
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));

    press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
    assert!(matches!(
        engine.try_recv(),
        Ok(EngineRequest::OpenControlBoard { step_name }) if step_name == "build"
    ));
    assert!(build.cancelled() && !lint.cancelled() && !sequential_cancelled(&app));
    // The board itself arrives as a command dialog; until then, and after
    // it is closed, the cancelled countdown stays closed.
    tick_countdown(&mut app, &build, 6);
    assert_eq!(modal_after_tick(&mut app), None);
    end_countdown(&mut app, &build);
    assert_eq!(modal_after_tick(&mut app), None);
    drop(app);
    s.finish();
}

async fn ctrl_s_always_switches_the_on_screen_agent(id: &'static str, backbone: bool) {
    let s = TestSandbox::for_test(TestCase::component(id));
    let mut app = app(&s);
    let [mut build, lint] = group(&mut app, backbone);
    start_countdown(&mut app, &lint, 5);
    let focused = |app: &App| app.active_tab().focused_slot().unwrap().step_name.clone();

    // No modal: `build` has no countdown of its own.
    assert_eq!(modal_after_tick(&mut app), None);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(focused(&app), "lint");
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("lint"));
    // With the modal up, Ctrl-S still switches, and the modal follows.
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(focused(&app), "build");
    assert_eq!(modal_after_tick(&mut app), None);
    assert!(build.typed().is_empty(), "Ctrl-S is not agent input here");
    // A dismissed countdown stays dismissed across switches.
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("lint"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(lint.cancelled());
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
    assert_eq!(focused(&app), "lint");
    tick_countdown(&mut app, &lint, 4);
    assert_eq!(modal_after_tick(&mut app), None);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn ctrl_s_always_switches_the_on_screen_agent_with_a_backbone() {
    ctrl_s_always_switches_the_on_screen_agent(
        "frontend::tui::contracts::yolo_countdown::ctrl_s_always_switches_the_on_screen_agent_with_a_backbone",
        true,
    )
    .await;
}

#[tokio::test]
async fn ctrl_s_always_switches_the_on_screen_agent_without_a_backbone() {
    ctrl_s_always_switches_the_on_screen_agent(
        "frontend::tui::contracts::yolo_countdown::ctrl_s_always_switches_the_on_screen_agent_without_a_backbone",
        false,
    )
    .await;
}

/// A sequential agent's countdown: Esc cancels it, it stays closed while the
/// engine acknowledges, and the next countdown shows again.
#[tokio::test]
async fn esc_on_a_sequential_countdown_keeps_it_closed_until_it_ends() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::yolo_countdown::esc_on_a_sequential_countdown_keeps_it_closed_until_it_ends",
    ));
    let mut app = app(&s);
    let tab = app.active_tab_mut();
    tab.execution_phase = tabs::ExecutionPhase::Running {
        command: "exec workflow".into(),
    };
    let launch_id = tab.shared.container.launch_id();
    tab.start_container(LaunchMetadata::unknown(launch_id), String::new(), 80, 24);
    tab.container_window_state = tabs::ContainerWindowState::Maximized;
    let set = |app: &App, remaining_secs: Option<u64>| {
        *app.active_tab().shared.yolo_state.lock().unwrap() =
            remaining_secs.map(|remaining_secs| YoloState {
                step_name: "build".into(),
                remaining_secs,
                kind: Default::default(),
            });
    };
    set(&app, Some(7));
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    assert_eq!(
        modal(&app).as_deref(),
        Some("build"),
        "a key closed the modal"
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(sequential_cancelled(&app));
    set(&app, Some(6));
    assert_eq!(modal_after_tick(&mut app), None);
    set(&app, None);
    assert_eq!(modal_after_tick(&mut app), None);
    set(&app, Some(30));
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    drop(app);
    s.finish();
}
