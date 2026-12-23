//! WI 0113: every live agent window presents the launch Layer 2 published
//! for it — identity, runtime label, transport indicator and status colour —
//! through the one frame presenter, whatever route opened the window.
//!
//! Each journey feeds real `ContainerSlotEvent`s through the tab's own event
//! application (`drain_container_slot_events`) and reads the result back from
//! a full `render_frame` on a `TestBackend`, in both window sizes.
use super::*;
use crate::command::instance::feeds::{ContainerSlotEvent, ContainerSlotIo};
use crate::data::config::agents::LaunchMode;
use crate::data::config::runtime::RuntimeKind;
use crate::data::instance_snapshot::{SlotId, SlotSnapshot};
use crate::data::launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata, LaunchSubject};
use crate::data::program_status::{EffectiveStatus, ProgramState};
use crate::data::session::AgentName;
use crate::engine::workflow::actions::CountdownKind;
use crate::frontend::tui::frame_presenter::FrameLayout;
use ratatui::style::Color;

const WIDTH: u16 = 150;
const HEIGHT: u16 = 44;

fn agent(name: &str, runtime: Option<RuntimeKind>) -> LaunchFacts {
    LaunchFacts::agent(AgentName::new(name).unwrap(), None).on_runtime(runtime)
}

fn io() -> ContainerSlotIo {
    let (_output, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, _stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let (resize_tx, _resize_rx) = tokio::sync::mpsc::unbounded_channel();
    ContainerSlotIo {
        claim_tx: None,
        stdout_rx: stdout_rx.into(),
        stdin_tx,
        resize_tx,
    }
}

fn report(state: ProgramState) -> EffectiveStatus {
    EffectiveStatus {
        state,
        kind: None,
        progress: None,
        msg: None,
        app: None,
        id: None,
    }
}

/// Open the tab's first window exactly as `App::bind_submitted` does: with
/// the submitted launch (unknown until the command describes it).
fn submit(app: &mut App) -> LaunchId {
    let tab = app.active_tab_mut();
    let launch_id = tab.shared.container.launch_id();
    tab.start_container(LaunchMetadata::unknown(launch_id), String::new(), 80, 24);
    tab.execution_phase = tabs::ExecutionPhase::Running {
        command: "exec workflow".into(),
    };
    tab.container_window_state = tabs::ContainerWindowState::Maximized;
    launch_id
}

fn apply(app: &mut App, events: impl IntoIterator<Item = ContainerSlotEvent>) {
    let lifecycle = app.active_tab().shared.container.clone();
    for event in events {
        lifecycle.push(event);
    }
    let tab = app.active_tab_mut();
    tab.drain_container_slot_events();
    if !tab.container_slots.is_empty()
        && tab.container_window_state == tabs::ContainerWindowState::Hidden
    {
        tab.container_window_state = tabs::ContainerWindowState::Maximized;
    }
}

/// One rendered live frame: its title/bar text and its border colour.
#[derive(Debug)]
struct Shown {
    text: String,
    color: Color,
}

/// Render the whole frame in `state` and return every live frame on screen
/// (overlay title and minimized bars), top to bottom. A frame is found by its
/// `🔒` marker; its colour is that of the border cell just left of it.
fn frames(app: &mut App, state: tabs::ContainerWindowState) -> Vec<Shown> {
    app.active_tab_mut().container_window_state = state;
    let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    terminal
        .draw(|frame| render::render_frame(app, frame))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let mut shown = Vec::new();
    // Below the 3-row tab bar, whose label may carry a status glyph (`🔒`
    // is also the blocked glyph).
    for y in 3..HEIGHT {
        let row: Vec<_> = (0..WIDTH).map(|x| &buffer[(x, y)]).collect();
        let Some(lock) = row.iter().position(|cell| cell.symbol() == "🔒") else {
            continue;
        };
        let border = row[..lock]
            .iter()
            .rev()
            .find(|cell| matches!(cell.symbol(), "╭" | "│"))
            .expect("a live frame's title sits inside its border");
        shown.push(Shown {
            text: row_text(row.iter().copied()),
            color: border.fg,
        });
    }
    shown
}

/// Both window sizes of a one-slot tab.
fn both(app: &mut App) -> [Shown; 2] {
    let mut max = frames(app, tabs::ContainerWindowState::Maximized);
    let mut min = frames(app, tabs::ContainerWindowState::Minimized);
    assert_eq!((max.len(), min.len()), (1, 1), "{max:?} {min:?}");
    [max.remove(0), min.remove(0)]
}

fn find<'a>(shown: &'a [Shown], needle: &str) -> &'a Shown {
    shown
        .iter()
        .find(|frame| frame.text.contains(needle))
        .unwrap_or_else(|| panic!("no frame shows {needle:?}: {shown:?}"))
}

#[tokio::test]
async fn sequential_launches_replace_identity_runtime_and_status_in_both_sizes() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::sequential_launches_replace_identity_runtime_and_status_in_both_sizes",
    ));
    let mut app = app(&s);
    let first = submit(&mut app);

    // Before the command describes its launch the window is visibly unknown:
    // a neutral placeholder, no runtime and no previewed agent.
    for frame in both(&mut app) {
        assert!(frame.text.contains("🔒 agent "), "{}", frame.text);
        assert!(!frame.text.contains('('), "{}", frame.text);
        assert_eq!(frame.color, Color::Green);
    }

    // A description of some other launch is not this window's.
    apply(
        &mut app,
        [ContainerSlotEvent::LaunchDescribed {
            launch: LaunchMetadata::new(
                LaunchId::new(),
                agent("intruder", Some(RuntimeKind::Docker)),
            ),
        }],
    );
    for frame in both(&mut app) {
        assert!(!frame.text.contains("intruder"), "{}", frame.text);
    }

    // Every backend's label, each published by its own launch. The custom
    // agent keeps its configured name; nothing is copied from launch to launch.
    let launches = [
        (
            agent("claude", Some(RuntimeKind::Docker)),
            "(containerized)",
        ),
        (
            agent("my-reviewer", Some(RuntimeKind::AppleContainers)).for_step("review"),
            "(containerized)",
        ),
        (
            agent("claude", Some(RuntimeKind::BuiltinExperimental)).for_step("verify"),
            "(microvm)",
        ),
    ];
    let mut previous: Option<(LaunchId, String)> = None;
    for (index, (facts, runtime_label)) in launches.into_iter().enumerate() {
        let name = facts.subject.label().unwrap().to_string();
        let step = facts.step.clone();
        let launch_id = if index == 0 {
            apply(
                &mut app,
                [ContainerSlotEvent::LaunchDescribed {
                    launch: LaunchMetadata::new(first, facts),
                }],
            );
            first
        } else {
            let mut lifecycle = app.active_tab().shared.container.clone();
            let launch = LaunchMetadata::new(LaunchId::new(), facts);
            let id = launch.launch_id;
            lifecycle.launch(launch, io());
            app.active_tab_mut().drain_container_slot_events();
            app.active_tab_mut().container_window_state = tabs::ContainerWindowState::Maximized;
            id
        };
        let [max, min] = both(&mut app);
        let expected = format!("🔒 {name} {runtime_label}");
        assert!(max.text.contains(&expected), "{}", max.text);
        assert!(min.text.contains(&expected), "{}", min.text);
        if let Some(step) = step {
            assert!(max.text.contains(&format!("— {step}")), "{}", max.text);
            assert!(min.text.contains(&format!("[{step}]")), "{}", min.text);
        }
        // A new launch starts green: the previous launch's report is gone.
        assert_eq!((max.color, min.color), (Color::Green, Color::Green));
        if let Some((old_id, old_name)) = &previous {
            if old_name != &name {
                assert!(!max.text.contains(old_name.as_str()), "{}", max.text);
            }
            // A late running report of the replaced launch never renames
            // the window that now shows the new one.
            apply(
                &mut app,
                [ContainerSlotEvent::SequentialRunning {
                    launch_id: *old_id,
                    container_name: "stale-container".into(),
                }],
            );
            assert!(!both(&mut app)[0].text.contains("stale-container"));
        }
        // This launch reports, which colours both sizes.
        app.active_tab_mut().container_slots[0]
            .set_program_status(Some(report(ProgramState::Working)));
        for frame in both(&mut app) {
            assert_eq!(frame.color, Color::Blue, "{}", frame.text);
        }
        previous = Some((launch_id, name));
    }
    drop(app);
    s.finish();
}

#[tokio::test]
async fn reported_state_alone_colours_frames_and_a_clear_returns_green() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::reported_state_alone_colours_frames_and_a_clear_returns_green",
    ));
    let mut app = app(&s);
    submit(&mut app);
    let build = LaunchMetadata::new(
        LaunchId::new(),
        agent("claude", Some(RuntimeKind::Docker)).for_step("build"),
    );
    let id = build.launch_id;
    apply(
        &mut app,
        [
            ContainerSlotEvent::GroupStarted,
            ContainerSlotEvent::Launched {
                launch: build,
                io: Some(io()),
            },
        ],
    );
    let step = || "build".to_string();
    for (state, color) in [
        (Some(ProgramState::Working), Color::Blue),
        (Some(ProgramState::Blocked), Color::Yellow),
        (Some(ProgramState::Error), Color::Red),
        (Some(ProgramState::Done), Color::Green),
        (Some(ProgramState::Idle), Color::Green),
        (None, Color::Green),
    ] {
        apply(
            &mut app,
            [ContainerSlotEvent::Reported {
                step_name: step(),
                launch_id: id,
                status: state.map(report),
            }],
        );
        for frame in both(&mut app) {
            assert_eq!(frame.color, color, "{state:?}: {}", frame.text);
            if let Some(
                state @ (ProgramState::Working | ProgramState::Blocked | ProgramState::Error),
            ) = state
            {
                assert!(frame.text.contains(state.as_str()), "{}", frame.text);
            }
        }
    }

    // Stuck and the yolo countdown are text indicators; neither recolours.
    apply(
        &mut app,
        [
            ContainerSlotEvent::Stuck {
                step_name: step(),
                launch_id: id,
            },
            ContainerSlotEvent::CountdownKind {
                step_name: step(),
                launch_id: id,
                kind: CountdownKind::default(),
            },
            ContainerSlotEvent::YoloStarted {
                step_name: step(),
                launch_id: id,
                cancel_flag: Default::default(),
            },
            ContainerSlotEvent::YoloTick {
                step_name: step(),
                launch_id: id,
                remaining_secs: 7,
            },
        ],
    );
    for frame in both(&mut app) {
        assert!(frame.text.contains("⚠ 🔒 claude"), "{}", frame.text);
        assert!(frame.text.contains("Yolo in 7s"), "{}", frame.text);
        assert_eq!(frame.color, Color::Green, "{}", frame.text);
    }
    // A report wins over the silence warning and owns the colour.
    apply(
        &mut app,
        [ContainerSlotEvent::Reported {
            step_name: step(),
            launch_id: id,
            status: Some(report(ProgramState::Blocked)),
        }],
    );
    for frame in both(&mut app) {
        assert!(!frame.text.contains('⚠'), "{}", frame.text);
        assert_eq!(frame.color, Color::Yellow, "{}", frame.text);
    }
    apply(
        &mut app,
        [
            ContainerSlotEvent::Unstuck {
                step_name: step(),
                launch_id: id,
            },
            ContainerSlotEvent::YoloFinished {
                step_name: step(),
                launch_id: id,
            },
            ContainerSlotEvent::Reported {
                step_name: step(),
                launch_id: id,
                status: None,
            },
        ],
    );
    for frame in both(&mut app) {
        assert!(!frame.text.contains("Yolo in"), "{}", frame.text);
        assert_eq!(frame.color, Color::Green, "{}", frame.text);
    }
    drop(app);
    s.finish();
}

#[tokio::test]
async fn mixed_acp_and_stdio_siblings_share_one_frame_and_colour_policy() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::mixed_acp_and_stdio_siblings_share_one_frame_and_colour_policy",
    ));
    let mut app = app(&s);
    submit(&mut app);
    let plan = LaunchMetadata::new(
        LaunchId::new(),
        agent("claude", Some(RuntimeKind::Docker)).for_step("plan"),
    );
    let review = LaunchMetadata::new(
        LaunchId::new(),
        agent("my-reviewer", Some(RuntimeKind::BuiltinExperimental))
            .via(LaunchMode::Acp)
            .for_step("review"),
    );
    let review_id = review.launch_id;
    apply(
        &mut app,
        [
            ContainerSlotEvent::GroupStarted,
            ContainerSlotEvent::Launched {
                launch: plan,
                io: Some(io()),
            },
            ContainerSlotEvent::Launched {
                launch: review,
                io: Some(io()),
            },
        ],
    );
    for state in [
        tabs::ContainerWindowState::Maximized,
        tabs::ContainerWindowState::Minimized,
    ] {
        let shown = frames(&mut app, state);
        assert_eq!(shown.len(), 2, "{shown:?}");
        let plan = find(&shown, "claude");
        let review = find(&shown, "my-reviewer");
        assert!(
            plan.text.contains("🔒 claude (containerized)"),
            "{}",
            plan.text
        );
        assert!(!plan.text.contains("[ACP]"), "{}", plan.text);
        // ACP is a transport indicator beside the real isolation label.
        assert!(
            review.text.contains("🔒 my-reviewer (microvm) [ACP]"),
            "{}",
            review.text
        );
        assert_eq!((plan.color, review.color), (Color::Green, Color::Green));
    }
    // No fixed ACP colour survives anywhere: the tab and the execution window
    // follow the same rules for either transport.
    app.active_tab_mut().focused_slot_idx = 1;
    app.active_tab_mut().container_window_state = tabs::ContainerWindowState::Maximized;
    assert_eq!(tabs::tab_color(app.active_tab()), Color::Green);
    assert_eq!(
        tabs::window_border_color(
            &tabs::ExecutionPhase::Done {
                command: "exec workflow".into(),
                exit_code: 0
            },
            true
        ),
        Color::Green
    );
    // Each sibling reports for itself; the ACP sibling's report colours only
    // its own frame.
    apply(
        &mut app,
        [ContainerSlotEvent::Reported {
            step_name: "review".into(),
            launch_id: review_id,
            status: Some(report(ProgramState::Error)),
        }],
    );
    let shown = frames(&mut app, tabs::ContainerWindowState::Minimized);
    assert_eq!(find(&shown, "my-reviewer").color, Color::Red);
    assert_eq!(find(&shown, "claude").color, Color::Green);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn a_retry_or_reattach_under_one_step_name_is_a_new_launch() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::a_retry_or_reattach_under_one_step_name_is_a_new_launch",
    ));
    let mut app = app(&s);
    submit(&mut app);
    let a = LaunchMetadata::new(
        LaunchId::new(),
        agent("claude", Some(RuntimeKind::Docker)).for_step("build"),
    );
    let a_id = a.launch_id;
    apply(
        &mut app,
        [
            ContainerSlotEvent::GroupStarted,
            ContainerSlotEvent::Launched {
                launch: a.clone(),
                io: Some(io()),
            },
            ContainerSlotEvent::Reported {
                step_name: "build".into(),
                launch_id: a_id,
                status: Some(report(ProgramState::Error)),
            },
        ],
    );
    assert_eq!(both(&mut app)[1].color, Color::Red);
    // The same launch announced again changes nothing.
    apply(
        &mut app,
        [ContainerSlotEvent::Launched {
            launch: a,
            io: None,
        }],
    );
    assert_eq!(app.active_tab().container_slots.len(), 1);
    assert_eq!(both(&mut app)[1].color, Color::Red);

    // The retry runs another agent on another runtime under the same step.
    let b = LaunchMetadata::new(
        LaunchId::new(),
        agent("codex", Some(RuntimeKind::BuiltinExperimental)).for_step("build"),
    );
    let b_id = b.launch_id;
    apply(
        &mut app,
        [ContainerSlotEvent::Launched {
            launch: b,
            io: Some(io()),
        }],
    );
    // Late updates of the first launch are not the retry's.
    apply(
        &mut app,
        [
            ContainerSlotEvent::Reported {
                step_name: "build".into(),
                launch_id: a_id,
                status: Some(report(ProgramState::Blocked)),
            },
            ContainerSlotEvent::Stuck {
                step_name: "build".into(),
                launch_id: a_id,
            },
            ContainerSlotEvent::ContainerName {
                step_name: "build".into(),
                launch_id: a_id,
                container_name: "old-container".into(),
            },
            ContainerSlotEvent::Exited {
                step_name: "build".into(),
                launch_id: Some(a_id),
            },
            ContainerSlotEvent::AttachedExited {
                step_name: "build".into(),
                launch_id: a_id,
            },
        ],
    );
    assert_eq!(app.active_tab().container_slots.len(), 1);
    for frame in both(&mut app) {
        assert!(frame.text.contains("🔒 codex (microvm) "), "{}", frame.text);
        assert!(!frame.text.contains("claude"), "{}", frame.text);
        assert!(!frame.text.contains("old-container"), "{}", frame.text);
        assert!(!frame.text.contains('⚠'), "{}", frame.text);
        assert_eq!(frame.color, Color::Green, "{}", frame.text);
    }
    // The retry's own exit removes it.
    apply(
        &mut app,
        [ContainerSlotEvent::Exited {
            step_name: "build".into(),
            launch_id: Some(b_id),
        }],
    );
    assert!(app.active_tab().container_slots.is_empty());
    drop(app);
    s.finish();
}

#[tokio::test]
async fn a_dormant_backbone_keeps_its_own_launch_through_a_parallel_group() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::a_dormant_backbone_keeps_its_own_launch_through_a_parallel_group",
    ));
    let mut app = app(&s);
    let leader = submit(&mut app);
    apply(
        &mut app,
        [ContainerSlotEvent::LaunchDescribed {
            launch: LaunchMetadata::new(
                leader,
                agent("claude", Some(RuntimeKind::BuiltinExperimental)).for_step("leader"),
            ),
        }],
    );
    app.active_tab_mut().container_slots[0].set_program_status(Some(report(ProgramState::Working)));
    apply(
        &mut app,
        [
            ContainerSlotEvent::GroupStarted,
            ContainerSlotEvent::Launched {
                launch: LaunchMetadata::new(
                    LaunchId::new(),
                    agent("codex", Some(RuntimeKind::Docker)).for_step("a"),
                ),
                io: Some(io()),
            },
            ContainerSlotEvent::Launched {
                launch: LaunchMetadata::new(
                    LaunchId::new(),
                    agent("my-reviewer", Some(RuntimeKind::Docker)).for_step("b"),
                ),
                io: Some(io()),
            },
        ],
    );
    let shown = frames(&mut app, tabs::ContainerWindowState::Minimized);
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert!(shown.iter().all(|frame| !frame.text.contains("leader")));

    // The leader's launch is described while it is dormant (its facts were
    // late). Only the dormant backbone showing that launch takes them.
    apply(
        &mut app,
        [ContainerSlotEvent::LaunchDescribed {
            launch: LaunchMetadata::new(
                leader,
                agent("claude", Some(RuntimeKind::BuiltinExperimental)).for_step("leader"),
            ),
        }],
    );
    apply(
        &mut app,
        [
            ContainerSlotEvent::Exited {
                step_name: "a".into(),
                launch_id: None,
            },
            ContainerSlotEvent::Exited {
                step_name: "b".into(),
                launch_id: None,
            },
            ContainerSlotEvent::GroupFinished,
        ],
    );
    // Restored with its own launch and its own status; nothing from the
    // group's siblings.
    for frame in both(&mut app) {
        assert!(frame.text.contains("🔒 claude (microvm)"), "{}", frame.text);
        assert!(!frame.text.contains("codex"), "{}", frame.text);
        assert_eq!(frame.color, Color::Blue, "{}", frame.text);
    }
    assert_eq!(app.active_tab().container_slots[0].launch_id(), leader);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn reconnected_and_older_peer_slots_show_only_what_was_published() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::reconnected_and_older_peer_slots_show_only_what_was_published",
    ));
    let mut app = app(&s);
    submit(&mut app);
    // A current daemon's snapshot carries the launch; an older daemon's
    // carries only legacy fields. Its `sandboxed` bool is never a runtime.
    let current = SlotSnapshot::for_launch(
        SlotId(uuid::Uuid::new_v4()),
        LaunchMetadata::new(
            LaunchId::new(),
            agent("my-reviewer", Some(RuntimeKind::BuiltinExperimental)).for_step("current"),
        ),
        None,
        false,
    );
    let mut older = SlotSnapshot::for_launch(
        SlotId(uuid::Uuid::new_v4()),
        LaunchMetadata::new(
            LaunchId::new(),
            agent("claude", Some(RuntimeKind::BuiltinExperimental)).for_step("older"),
        ),
        None,
        false,
    );
    older.launch = None;
    // An older peer may still send `sandboxed: true`; it is never a runtime.
    older.sandboxed = true;
    let mut placeholder = SlotSnapshot::for_launch(
        SlotId(uuid::Uuid::new_v4()),
        LaunchMetadata::new(LaunchId::new(), LaunchFacts::default().for_step("odd")),
        None,
        false,
    );
    placeholder.launch = None;
    placeholder.agent_display_name = "attached agent".into();
    // An older peer's launch recorded on the removed Docker Sandboxes
    // runtime: readable, its runtime unknown and never another backend.
    let mut wire = serde_json::to_value(LaunchMetadata::new(
        LaunchId::new(),
        agent("codex", Some(RuntimeKind::Docker)).for_step("retired"),
    ))
    .unwrap();
    wire["runtime"] = serde_json::json!("sbx");
    let retired_launch: LaunchMetadata = serde_json::from_value(wire).unwrap();
    assert_eq!(retired_launch.facts.runtime, None);
    let retired =
        SlotSnapshot::for_launch(SlotId(uuid::Uuid::new_v4()), retired_launch, None, false);
    let mut events = vec![ContainerSlotEvent::GroupStarted];
    for slot in [&current, &older, &placeholder, &retired] {
        events.push(ContainerSlotEvent::Launched {
            launch: slot.launch_metadata(),
            io: Some(io()),
        });
    }
    apply(&mut app, events);
    for state in [
        tabs::ContainerWindowState::Maximized,
        tabs::ContainerWindowState::Minimized,
    ] {
        let shown = frames(&mut app, state);
        assert_eq!(shown.len(), 4, "{shown:?}");
        let current = find(&shown, "current");
        assert!(
            current.text.contains("🔒 my-reviewer (microvm)"),
            "{}",
            current.text
        );
        let older = find(&shown, "older");
        assert!(older.text.contains("🔒 claude "), "{}", older.text);
        assert!(!older.text.contains("(sandboxed)"), "{}", older.text);
        assert!(!older.text.contains("(microvm)"), "{}", older.text);
        assert!(!older.text.contains("(containerized)"), "{}", older.text);
        // A placeholder agent name is unknown, not an agent called that.
        let odd = find(&shown, "odd");
        assert!(odd.text.contains("🔒 agent "), "{}", odd.text);
        assert!(!odd.text.contains("attached agent"), "{}", odd.text);
        let retired = find(&shown, "retired");
        assert!(retired.text.contains("🔒 codex "), "{}", retired.text);
        for label in ["(sandboxed)", "(containerized)", "(microvm)"] {
            assert!(!retired.text.contains(label), "{}", retired.text);
        }
    }

    // Reconnect: the viewer drops its slots and rebinds the same step to a
    // fresh launch. The report of the dropped one does not follow it.
    let current_id = current.launch_metadata().launch_id;
    apply(
        &mut app,
        [ContainerSlotEvent::Reported {
            step_name: "current".into(),
            launch_id: current_id,
            status: Some(report(ProgramState::Error)),
        }],
    );
    let rebound = LaunchMetadata::new(
        LaunchId::new(),
        agent("my-reviewer", Some(RuntimeKind::BuiltinExperimental)).for_step("current"),
    );
    apply(
        &mut app,
        [
            ContainerSlotEvent::Exited {
                step_name: "current".into(),
                launch_id: None,
            },
            ContainerSlotEvent::Launched {
                launch: rebound,
                io: None,
            },
            ContainerSlotEvent::Reported {
                step_name: "current".into(),
                launch_id: current_id,
                status: Some(report(ProgramState::Blocked)),
            },
        ],
    );
    let shown = frames(&mut app, tabs::ContainerWindowState::Minimized);
    let current = find(&shown, "current");
    assert!(current.text.contains("(microvm)"), "{}", current.text);
    assert_eq!(current.color, Color::Green, "{}", current.text);
    drop(app);
    s.finish();
}

#[tokio::test]
async fn narrow_frames_fit_names_and_keep_the_reported_state() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::narrow_frames_fit_names_and_keep_the_reported_state",
    ));
    let mut app = app(&s);
    submit(&mut app);
    let launch = LaunchMetadata::new(
        LaunchId::new(),
        agent(
            "a-very-long-custom-agent-name",
            Some(RuntimeKind::BuiltinExperimental),
        )
        .for_step("audit-actions-and-ia"),
    );
    let id = launch.launch_id;
    apply(
        &mut app,
        [
            ContainerSlotEvent::GroupStarted,
            ContainerSlotEvent::Launched {
                launch,
                io: Some(io()),
            },
            ContainerSlotEvent::Reported {
                step_name: "audit-actions-and-ia".into(),
                launch_id: id,
                status: Some(EffectiveStatus {
                    progress: Some(42),
                    ..report(ProgramState::Working)
                }),
            },
        ],
    );
    let slot = &app.active_tab().container_slots[0];
    for width in [24u16, 40, 48, 64, 80] {
        for layout in [FrameLayout::Maximized, FrameLayout::Minimized] {
            let (left, right) = container_view::slot_frame(
                slot,
                " very-long-container-name | 1.0% | 20MiB | 42s ".into(),
            )
            .titles(layout, width);
            let used = unicode_width::UnicodeWidthStr::width(left.as_str())
                + unicode_width::UnicodeWidthStr::width(right.as_str());
            assert!(used <= usize::from(width - 2), "{width}: {left}{right}");
            assert!(left.contains("working"), "{width}: {left}");
            if width >= 64 {
                assert!(left.contains("— ◐ 42% working"), "{left}");
                assert!(left.contains("(microvm)"), "{left}");
            }
        }
    }
    // The rendered narrow frames agree with the pure titles.
    let mut terminal = Terminal::new(TestBackend::new(64, 30)).unwrap();
    terminal
        .draw(|frame| {
            container_view::render_container_bars(app.active_tab(), frame.area(), frame, false)
        })
        .unwrap();
    let text = row_text(terminal.backend().buffer().content.iter());
    assert!(text.contains("◐ 42% working"), "{text}");
    drop(app);
    s.finish();
}

#[tokio::test]
async fn a_phase_step_window_is_titled_by_its_step_not_an_agent() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::a_phase_step_window_is_titled_by_its_step_not_an_agent",
    ));
    let mut app = app(&s);
    submit(&mut app);
    let mut lifecycle = app.active_tab().shared.container.clone();
    lifecycle.launch(
        LaunchMetadata::new(
            LaunchId::new(),
            LaunchFacts::phase("[Setup] prepare workspace")
                .on_runtime(Some(RuntimeKind::Docker))
                .for_step("setup"),
        ),
        io(),
    );
    app.active_tab_mut().drain_container_slot_events();
    for frame in both(&mut app) {
        assert!(
            frame
                .text
                .contains("🔒 [Setup] prepare workspace (containerized) "),
            "{}",
            frame.text
        );
        assert!(!frame.text.contains("— setup"), "{}", frame.text);
    }
    // The post-exit summary names the finished launch the same way.
    app.active_tab_mut().container_window_state = tabs::ContainerWindowState::Maximized;
    lifecycle.exited(0);
    app.active_tab_mut().drain_container_slot_events();
    assert_eq!(
        app.active_tab()
            .last_container_summary
            .as_ref()
            .unwrap()
            .agent_display_name,
        "[Setup] prepare workspace"
    );
    assert!(matches!(
        app.active_tab().container_slots[0].launch.facts.subject,
        LaunchSubject::Phase { .. }
    ));
    drop(app);
    s.finish();
}

/// The production command frontend a workflow or attach drives, over
/// `feeds`. The returned dialog ends must outlive it.
#[allow(clippy::type_complexity)]
fn instance_frontend(
    feeds: crate::command::instance::feeds::TabCommandFeeds,
) -> (
    crate::command::instance::frontend::InstanceCommandFrontend,
    (
        std::sync::mpsc::Receiver<crate::data::dialog::DialogRequest>,
        std::sync::mpsc::Sender<crate::data::dialog::DialogResponse>,
    ),
) {
    use crate::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
    use crate::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    let (requests, requests_rx) = std::sync::mpsc::channel();
    let (responses, responses_rx) = std::sync::mpsc::channel();
    let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let frontend = InstanceCommandFrontend::new(
        parsed_input::parse("exec workflow example.toml", CommandCatalogue::get()).unwrap(),
        DialogChannels::new(requests, responses_rx),
        crate::engine::agent_runtime::frontend::AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        feeds,
    );
    (frontend, (requests_rx, responses))
}

#[tokio::test]
async fn leader_and_repair_reports_follow_the_live_window_and_tab() {
    use crate::command::launch::LaunchReports;
    use crate::engine::agent_runtime::{AgentFrontend, StuckEvent};
    use crate::engine::workflow::frontend::{EngineHandles, WorkflowFrontend};
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::leader_and_repair_reports_follow_the_live_window_and_tab",
    ));
    let mut app = app(&s);
    submit(&mut app);
    let (mut frontend, _dialogs) = instance_frontend(app.active_tab().shared.clone());
    for (role, state, color, glyph) in [
        ("leader", ProgramState::Working, Color::Blue, "◐"),
        ("leader-repair-1", ProgramState::Error, Color::Red, "✗"),
    ] {
        frontend.report_launch(agent("planner", Some(RuntimeKind::Docker)).for_step(role));
        let _io = frontend.take_io();
        let (tx, _) = tokio::sync::broadcast::channel(4);
        let tx = std::sync::Arc::new(tx);
        frontend.attach_engine(EngineHandles::stuck(tx.clone()));
        // The first report can arrive before the presenter sees the launch.
        tx.send(StuckEvent::Reported(Some(report(state)))).unwrap();
        let tab = app.active_tab_mut();
        tab.drain_container_slot_events();
        tab.drain_stuck_events();
        assert_eq!(tabs::tab_color(tab), color);
        let [max, min] = both(&mut app);
        assert_eq!((max.color, min.color), (color, color));
        assert!(max
            .text
            .contains(&format!("planner (containerized) — {role}")));
        assert!(min
            .text
            .contains(&format!("planner (containerized) [{role}]")));
        let screen = draw_rows(&mut app, WIDTH, HEIGHT);
        assert!(
            screen
                .lines()
                .nth(1)
                .unwrap()
                .contains(&format!("{glyph} exec workflow: {role}")),
            "{screen}"
        );

        frontend.report_container_exited(0);
        let tab = app.active_tab_mut();
        tab.drain_container_slot_events();
        tab.drain_stuck_events();
        assert_eq!(tab.tab_subcommand_label(WIDTH, true), "exec workflow");
        assert!(tab.program_status().is_none());
    }
    drop(app);
    s.finish();
}

/// What an attach's terminal bridge publishes for its target window.
fn attach_target() -> LaunchMetadata {
    LaunchMetadata::new(
        LaunchId::new(),
        agent("codex", Some(RuntimeKind::BuiltinExperimental)).for_step("attach"),
    )
}

/// WI 0113 F2: an attach (or run follower) retires its submit-time window by
/// launch. Locally and through the daemon relay, the tab ends with the target
/// window alone, focused — no blank `agent` window beside it.
#[tokio::test]
async fn an_attach_retires_the_submitted_window_locally_and_in_the_relay() {
    use crate::command::commands::attach::AttachCommandFrontend;
    use crate::command::instance::feeds::TabCommandFeeds;
    use crate::command::instance::relay::{InstanceEvent, TabRelay};
    use crate::data::frontend_protocol::TabKindWire;
    use crate::data::ids::TabId;
    use crate::data::ids::TerminalId;
    use crate::data::instance_snapshot::InstanceDelta;
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::an_attach_retires_the_submitted_window_locally_and_in_the_relay",
    ));

    // Local: the tab's own command frontend.
    let mut app = app(&s);
    submit(&mut app);
    let (mut local, _dialogs) = instance_frontend(app.active_tab().shared.clone());
    local.begin_attach(&TerminalId::new());
    apply(
        &mut app,
        [ContainerSlotEvent::Launched {
            launch: attach_target(),
            io: Some(io()),
        }],
    );
    let tab = app.active_tab();
    assert_eq!(tab.container_slots.len(), 1);
    assert_eq!(tab.focused_slot().unwrap().step_name, "attach");
    for state in [
        tabs::ContainerWindowState::Maximized,
        tabs::ContainerWindowState::Minimized,
    ] {
        let shown = frames(&mut app, state);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            shown[0].text.contains("🔒 codex (microvm)"),
            "{}",
            shown[0].text
        );
    }

    // Relay: the same producer calls on a daemon tab's feeds.
    let session = app.active_tab().session.clone();
    let feeds = TabCommandFeeds::new();
    let mut relay = TabRelay::new(
        TabId::new(),
        &session,
        TabKindWire::Normal,
        feeds.clone(),
        None,
        (80, 24),
    );
    let bound = feeds.container.launch_id();
    feeds
        .container
        .push(ContainerSlotEvent::SequentialLaunched {
            launch: LaunchMetadata::unknown(bound),
            io: io(),
        });
    relay.pump(Some(&session));
    let (mut daemon, _dialogs) = instance_frontend(feeds.clone());
    daemon.begin_attach(&TerminalId::new());
    feeds.container.push(ContainerSlotEvent::Launched {
        launch: attach_target(),
        io: None,
    });
    let events = relay.pump(Some(&session));
    assert!(
        events.iter().any(|event| matches!(event,
            InstanceEvent::Delta(InstanceDelta::SlotExited { slot_id, retired: true, .. })
                if *slot_id == SlotId(bound.0))),
        "a viewer is told the bound window was retired"
    );
    let snapshot = relay.snapshot();
    assert_eq!(snapshot.slots.len(), 1, "{:?}", snapshot.slots);
    assert_eq!(snapshot.slots[0].step_name, "attach");
    assert_eq!(snapshot.focused_slot, Some(snapshot.slots[0].slot_id));
    drop(relay);
    drop(app);
    s.finish();
}

/// WI 0113 F3: a viewer that adopts a run whose only live windows are group
/// steps retires its provisional bound window; after the group, the next
/// sequential launch opens its own window. These are the events the remote
/// adapter queues for that snapshot (see the remote contracts).
#[tokio::test]
async fn a_step_only_adoption_shows_the_steps_then_the_next_sequential_launch() {
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::a_step_only_adoption_shows_the_steps_then_the_next_sequential_launch",
    ));
    let mut app = app(&s);
    let bound = submit(&mut app);
    let step = LaunchMetadata::new(
        LaunchId::new(),
        agent("claude", Some(RuntimeKind::Docker)).for_step("review"),
    );
    apply(
        &mut app,
        [
            ContainerSlotEvent::LaunchDescribed {
                launch: LaunchMetadata::unknown(bound),
            },
            ContainerSlotEvent::SequentialRetired { launch_id: bound },
            ContainerSlotEvent::Launched {
                launch: step,
                io: Some(io()),
            },
        ],
    );
    assert_eq!(app.active_tab().focused_slot().unwrap().step_name, "review");
    let [max, min] = both(&mut app);
    for frame in [max, min] {
        assert!(
            frame.text.contains("🔒 claude (containerized)"),
            "{}",
            frame.text
        );
    }

    let next = LaunchMetadata::new(
        LaunchId::new(),
        agent("codex", Some(RuntimeKind::AppleContainers)).for_step("publish"),
    );
    apply(
        &mut app,
        [
            ContainerSlotEvent::GroupFinished,
            ContainerSlotEvent::SequentialLaunched {
                launch: next,
                io: io(),
            },
        ],
    );
    let [max, min] = both(&mut app);
    for frame in [max, min] {
        assert!(
            frame.text.contains("🔒 codex (containerized)"),
            "{}",
            frame.text
        );
    }
    drop(app);
    s.finish();
}

/// WI 0113 F7: a launch that has not published its container name is not
/// sampled, and a sample of any other container (another tab's, a previous
/// launch's) never lands in its stats or its post-exit averages.
#[tokio::test]
async fn a_launch_without_a_container_name_gets_no_other_containers_stats() {
    use crate::engine::agent_runtime::execution::AgentStats;
    use crate::frontend::tui::app::stats_poll_targets;
    let s = TestSandbox::for_test(TestCase::component(
        "frontend::tui::contracts::launch_frames::a_launch_without_a_container_name_gets_no_other_containers_stats",
    ));
    let mut app = app(&s);
    let launch = submit(&mut app);
    let sample = |name: &str, cpu: f64| AgentStats {
        name: name.into(),
        cpu_percent: cpu,
        memory_mb: cpu * 10.0,
    };
    let record = |app: &mut App, stats: AgentStats| {
        app.active_tab_mut()
            .focused_slot_mut()
            .and_then(|slot| slot.container_info.as_mut())
            .unwrap()
            .record_stats(stats);
    };

    // Another container is running, but this launch has no name yet.
    assert!(stats_poll_targets(app.active_tab()).is_empty());
    record(&mut app, sample("awman-other", 90.0));

    apply(
        &mut app,
        [ContainerSlotEvent::SequentialRunning {
            launch_id: launch,
            container_name: "awman-mine".into(),
        }],
    );
    assert_eq!(
        stats_poll_targets(app.active_tab()),
        vec![(
            launch.to_string(),
            crate::command::stats_sampler::StatsTarget::Named("awman-mine".into())
        )]
    );
    record(&mut app, sample("awman-other", 90.0));
    record(&mut app, sample("awman-mine", 10.0));
    let info = app
        .active_tab()
        .focused_slot()
        .unwrap()
        .container_info
        .clone()
        .unwrap();
    assert_eq!(info.stats_history, vec![(10.0, 100.0)]);
    assert_eq!(info.latest_stats.unwrap().name, "awman-mine");

    apply(
        &mut app,
        [ContainerSlotEvent::SequentialExited {
            launch_id: launch,
            exit_code: 0,
        }],
    );
    let summary = app.active_tab().last_container_summary.clone().unwrap();
    assert_eq!(
        (summary.avg_cpu.as_str(), summary.avg_memory.as_str()),
        ("10.0%", "100MiB")
    );
    drop(app);
    s.finish();
}
