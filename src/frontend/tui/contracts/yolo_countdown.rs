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
                    claim_tx: None,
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
        Ok(EngineRequest::OpenControlBoard { step_name, launch_id: Some(id) }) if step_name == "build" && id == app.active_tab().focused_slot().unwrap().launch_id()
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
                generation: 0,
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

    // A view that never observes the dismissed countdown end (a remote
    // viewer that reconnects into the next one) still shows the next one: a
    // countdown with more time left than the dismissed one had is new.
    set(&app, Some(25));
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    set(&app, Some(24));
    assert_eq!(modal_after_tick(&mut app), None);
    set(&app, Some(30));
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    drop(app);
    s.finish();
}

/// #126/#139: normal agent -> teardown shell -> failed shell -> `on_failure`
/// agent -> retried shell, as the production command frontend publishes it
/// for the engine's hook order. Each execution's view ends (its tail drained
/// into it) before the next launch takes the window, the window always shows
/// the newest execution, and a countdown the user dismissed for one
/// execution — or an Esc left over from it — never hides or cancels the
/// next execution's countdown.
#[tokio::test]
async fn remediation_handoff_selects_each_execution_and_drops_stale_dismissals() {
    use crate::data::launch_metadata::LaunchSubject;
    use crate::data::session::AgentName;
    use crate::data::workflow_definition::WorkflowStep;
    use crate::data::workflow_state::PhaseKind;
    use crate::engine::workflow::actions::{CountdownKind, YoloTickOutcome};
    use crate::engine::workflow::frontend::WorkflowFrontend;
    use std::time::Duration;
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::yolo_countdown::remediation_handoff_selects_each_execution_and_drops_stale_dismissals",
    ));
    let mut app = app(&s);
    let tab = app.active_tab_mut();
    tab.execution_phase = tabs::ExecutionPhase::Running {
        command: "exec workflow".into(),
    };
    let agent_launch = tab.shared.container.launch_id();
    tab.start_container(LaunchMetadata::unknown(agent_launch), String::new(), 80, 24);
    tab.container_window_state = tabs::ContainerWindowState::Maximized;
    let (requests, _requests_rx) = std::sync::mpsc::channel();
    let (_responses, responses_rx) = std::sync::mpsc::channel();
    let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut frontend = crate::command::instance::frontend::InstanceCommandFrontend::new(
        crate::command::dispatch::parsed_input::parse(
            "exec workflow example.toml",
            crate::command::dispatch::catalogue::CommandCatalogue::get(),
        )
        .unwrap(),
        crate::command::instance::frontend::DialogChannels::new(requests, responses_rx),
        crate::engine::agent_runtime::frontend::AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        app.active_tab().shared.clone(),
    );
    let sync = |app: &mut App| app.active_tab_mut().drain_container_slot_events();
    let shown = |app: &App| {
        let slot = app.active_tab().focused_slot().expect("a window is shown");
        (slot.launch_id(), slot.launch.facts.subject.clone())
    };
    let tick = |frontend: &mut crate::command::instance::frontend::InstanceCommandFrontend,
                label: &str| {
        frontend
            .yolo_countdown_tick(label, Duration::from_secs(7), Duration::from_secs(10))
            .unwrap()
    };

    // The step's agent reports done; the user dismisses its countdown.
    frontend.yolo_countdown_started("build", CountdownKind::AgentDone);
    assert_eq!(tick(&mut frontend, "build"), YoloTickOutcome::Continue);
    assert_eq!(modal_after_tick(&mut app).as_deref(), Some("build"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(tick(&mut frontend, "build"), YoloTickOutcome::Cancel);
    // The agent exits; the teardown shell streams and fails.
    frontend.report_container_exited(0);
    frontend.on_phase_step_started(PhaseKind::Teardown, "npm test");
    frontend.on_phase_step_output(PhaseKind::Teardown, "1 test failed");
    sync(&mut app);
    let (shell_launch, subject) = shown(&app);
    assert_ne!(shell_launch, agent_launch);
    assert!(
        matches!(subject, LaunchSubject::Phase { .. }),
        "{subject:?}"
    );
    assert_eq!(app.active_tab().container_slots.len(), 1);
    frontend.on_phase_step_attempt_failed(PhaseKind::Teardown, "npm test", 3);
    // A stale Esc arrives after the shell's countdown-free run ended.
    app.active_tab()
        .shared
        .yolo_cancel_flag
        .store(true, Ordering::SeqCst);
    // The failed shell's view ends with its output before the agent's.
    {
        let lifecycle = app.active_tab().shared.container.clone();
        let queued = lifecycle.events.lock().unwrap();
        assert_eq!(queued.len(), 1, "only the failed attempt's exit is queued");
        assert!(
            matches!(
                queued.front(),
                Some(ContainerSlotEvent::SequentialExited { launch_id, exit_code: 3 })
                    if *launch_id == shell_launch
            ),
            "the failed attempt did not end its view"
        );
    }
    sync(&mut app);
    let screen = app
        .active_tab()
        .focused_slot()
        .unwrap()
        .vt100_parser
        .screen()
        .contents();
    assert!(screen.contains("1 test failed"), "{screen}");

    // The on_failure agent takes the window, as its own execution.
    let remediation = WorkflowStep {
        settings_profile: None,
        name: "__on_failure__".into(),
        depends_on: vec![],
        prompt_template: "fix it".into(),
        agent: Some("claude".into()),
        model: None,
        overlays: None,
        abort_on_failure: false,
        read_only_workspace: false,
        repo: None,
        repos: None,
    };
    frontend.report_step_interactive_launch(&remediation, "claude", None);
    frontend.publish_launch(LaunchFacts::agent(AgentName::new("claude").unwrap(), None));
    let label = "on_failure: npm test";
    frontend.yolo_countdown_started(label, CountdownKind::AgentDone);
    assert_eq!(
        tick(&mut frontend, label),
        YoloTickOutcome::Continue,
        "an Esc left over from an earlier execution cancelled this countdown"
    );
    sync(&mut app);
    let (fix_launch, subject) = shown(&app);
    assert!(fix_launch != shell_launch && fix_launch != agent_launch);
    assert!(matches!(subject, LaunchSubject::Agent(_)), "{subject:?}");
    assert_eq!(
        modal_after_tick(&mut app).as_deref(),
        Some(label),
        "the earlier execution's dismissal hid this countdown"
    );
    frontend.yolo_countdown_finished(label);
    frontend.report_container_exited(0);

    // The retried shell is announced as its own run of the step.
    frontend.on_phase_step_started(PhaseKind::Teardown, "npm test");
    frontend.on_phase_step_output(PhaseKind::Teardown, "all tests passed");
    sync(&mut app);
    let (retry_launch, subject) = shown(&app);
    assert!(retry_launch != fix_launch && retry_launch != shell_launch);
    assert!(
        matches!(&subject, LaunchSubject::Phase { title } if title.contains("npm test")),
        "{subject:?}"
    );
    assert_eq!(app.active_tab().container_slots.len(), 1);
    assert_eq!(modal_after_tick(&mut app), None);
    drop(frontend);
    drop(app);
    s.finish();
}
