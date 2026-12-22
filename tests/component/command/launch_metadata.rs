//! Launch publication through the Layer 2 command frontend (WI 0113).
//!
//! Every launch route hands `HasAgentFrontend::report_launch` the facts it
//! resolved; the command frontend pairs them with the launch's I/O and a
//! launch id in the container lifecycle queue, the projection the local TUI
//! and the daemon relay both consume. These drive the frontend through its
//! production traits, in the order the workflow engine and the command
//! factories call them, and read the queue. No TUI, no container.

use awman::command::commands::exec_workflow::ExecWorkflowCommandFrontend;
use awman::command::dispatch::{catalogue::CommandCatalogue, parsed_input};
use awman::command::instance::feeds::{ContainerSlotEvent, TabCommandFeeds};
use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
use awman::command::launch::LaunchReports;
use awman::data::config::agents::LaunchMode;
use awman::data::config::runtime::RuntimeKind;
use awman::data::launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata, LaunchSubject};
use awman::data::program_status::{EffectiveStatus, ProgramState};
use awman::data::session::AgentName;
use awman::data::workflow_definition::WorkflowStep;
use awman::data::workflow_state::PhaseKind;
use awman::engine::agent_runtime::frontend::{AgentFrontend, AgentIo, AgentStatus};
use awman::engine::workflow::frontend::WorkflowFrontend;

pub(super) struct Harness {
    pub(super) frontend: InstanceCommandFrontend,
    pub(super) feeds: TabCommandFeeds,
    // Keep the dialog ends alive for the frontend's lifetime.
    _dialogs: (
        std::sync::mpsc::Receiver<awman::data::dialog::DialogRequest>,
        std::sync::mpsc::Sender<awman::data::dialog::DialogResponse>,
    ),
}

impl Harness {
    pub(super) fn new(command: &str) -> Self {
        let feeds = TabCommandFeeds::new();
        let (requests, requests_rx) = std::sync::mpsc::channel();
        let (responses, responses_rx) = std::sync::mpsc::channel();
        let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let frontend = InstanceCommandFrontend::new(
            parsed_input::parse(command, CommandCatalogue::get()).unwrap(),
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
        Self {
            frontend,
            feeds,
            _dialogs: (requests_rx, responses),
        }
    }

    fn drain(&self) -> Vec<ContainerSlotEvent> {
        self.feeds
            .container
            .events
            .lock()
            .unwrap()
            .drain(..)
            .collect()
    }

    /// The engine's pre-launch hook, then the factory's facts, then the
    /// runtime taking the I/O and reporting the container running.
    fn run_sequential_step(&mut self, step: &str, facts: Option<LaunchFacts>, container: &str) {
        self.frontend
            .report_step_interactive_launch(&workflow_step(step), "claude", None);
        if let Some(facts) = facts {
            self.frontend.report_launch(facts);
        }
        let _io = self.frontend.take_io();
        self.frontend.report_status(AgentStatus::Running {
            container_name: container.into(),
        });
    }
}

fn workflow_step(name: &str) -> WorkflowStep {
    WorkflowStep {
        settings_profile: None,
        name: name.into(),
        depends_on: Vec::new(),
        prompt_template: String::new(),
        agent: None,
        model: None,
        overlays: None,
        abort_on_failure: false,
        read_only_workspace: false,
        repo: None,
        repos: None,
    }
}

fn agent(name: &str, model: Option<&str>) -> LaunchFacts {
    LaunchFacts::agent(AgentName::new(name).unwrap(), model.map(str::to_string))
}

fn sequential_launches(events: &[ContainerSlotEvent]) -> Vec<LaunchMetadata> {
    events
        .iter()
        .filter_map(|event| match event {
            ContainerSlotEvent::SequentialLaunched { launch, .. } => Some(launch.clone()),
            _ => None,
        })
        .collect()
}

fn step_launches(events: &[ContainerSlotEvent]) -> Vec<LaunchMetadata> {
    events
        .iter()
        .filter_map(|event| match event {
            ContainerSlotEvent::Launched { launch, .. } => Some(launch.clone()),
            _ => None,
        })
        .collect()
}

fn label(launch: &LaunchMetadata) -> Option<&str> {
    launch.facts.subject.label()
}

#[test]
fn the_first_slot_is_described_by_the_resolved_leader_and_a_repair_is_a_new_launch() {
    // `--agent claude` is the command default; the leader resolved to codex
    // (`--leader`/`defaultLeader`). Nothing at submission named an agent.
    let mut h = Harness::new("exec workflow --dynamic --agent claude");
    let submitted = h.feeds.container.launch_id();
    let leader = agent("codex", Some("gpt-5"))
        .on_runtime(Some(RuntimeKind::BuiltinExperimental))
        .via(LaunchMode::Stdio)
        .for_step("leader");
    h.frontend.report_launch(leader.clone());
    let events = h.drain();
    assert_eq!(events.len(), 1, "one description, no new slot");
    let ContainerSlotEvent::LaunchDescribed { launch } = &events[0] else {
        panic!("the submit-time slot is described in place");
    };
    assert_eq!(launch.launch_id, submitted);
    assert_eq!(launch.facts, leader);

    // The leader runs on the submit-time I/O; its container name belongs to
    // the described launch.
    let _io = h.frontend.take_io();
    h.frontend.report_status(AgentStatus::Running {
        container_name: "leader-1".into(),
    });
    let events = h.drain();
    assert!(matches!(
        &events[..],
        [ContainerSlotEvent::SequentialRunning { launch_id, .. }] if *launch_id == submitted
    ));

    // A repair loop relaunches the same leader under its repair label.
    let repair = leader.clone().for_step("leader-repair-1");
    h.frontend.report_launch(repair.clone());
    let events = h.drain();
    let launches = sequential_launches(&events);
    assert_eq!(launches.len(), 1);
    assert_ne!(launches[0].launch_id, submitted);
    assert_eq!(launches[0].facts, repair);
    assert!(!events
        .iter()
        .any(|e| matches!(e, ContainerSlotEvent::LaunchDescribed { .. })));
}

#[test]
fn sequential_steps_replace_identity_and_io_together() {
    let mut h = Harness::new("exec workflow example.toml");
    h.drain();
    let first = agent("claude", Some("opus"))
        .on_runtime(Some(RuntimeKind::Docker))
        .via(LaunchMode::Stdio)
        .for_step("implement");
    h.run_sequential_step("implement", Some(first.clone()), "c-1");
    // A custom agent keeps its configured name on a different backend.
    let second = agent("my-reviewer", None)
        .on_runtime(Some(RuntimeKind::BuiltinExperimental))
        .via(LaunchMode::Acp)
        .for_step("review");
    h.run_sequential_step("review", Some(second.clone()), "c-2");

    let events = h.drain();
    let launches = sequential_launches(&events);
    assert_eq!(launches.len(), 2, "one complete launch event per step");
    assert_eq!(launches[0].facts, first);
    assert_eq!(launches[1].facts, second);
    assert_eq!(label(&launches[1]), Some("my-reviewer"));
    assert_ne!(launches[0].launch_id, launches[1].launch_id);
    // Each container name is attached to its own launch, in order.
    let running: Vec<LaunchId> = events
        .iter()
        .filter_map(|e| match e {
            ContainerSlotEvent::SequentialRunning { launch_id, .. } => Some(*launch_id),
            _ => None,
        })
        .collect();
    assert_eq!(running, vec![launches[0].launch_id, launches[1].launch_id]);
}

#[test]
fn a_launch_that_publishes_nothing_is_unknown_never_the_previous_agent() {
    let mut h = Harness::new("exec workflow example.toml");
    h.drain();
    h.run_sequential_step("implement", Some(agent("claude", None)), "c-1");
    // A route that skips `report_launch` (and one whose I/O was already
    // taken): the window gets fresh I/O and unknown metadata.
    h.run_sequential_step("remediate", None, "c-2");
    let _io = h.frontend.take_io();
    let launches = sequential_launches(&h.drain());
    assert_eq!(launches.len(), 3);
    assert_eq!(label(&launches[0]), Some("claude"));
    for unknown in &launches[1..] {
        assert_eq!(unknown.facts, LaunchFacts::default());
    }
}

#[test]
fn parallel_and_dequeued_steps_open_their_own_slots_with_their_own_facts() {
    let mut h = Harness::new("exec workflow example.toml");
    h.drain();
    h.frontend
        .report_parallel_group_started(&["build".into(), "lint".into(), "docs".into()]);
    let facts = |name: &str, step: &str| {
        agent(name, None)
            .on_runtime(Some(RuntimeKind::AppleContainers))
            .via(LaunchMode::Stdio)
            .for_step(step)
    };
    for (step, name) in [("build", "claude"), ("lint", "codex")] {
        h.frontend
            .report_step_interactive_launch(&workflow_step(step), "ignored", None);
        h.frontend.report_launch(facts(name, step));
        let _io = h.frontend.take_io();
        h.frontend
            .report_parallel_step_launched(step, "ignored", None);
        h.frontend
            .report_parallel_step_container(step, &format!("{step}-c"));
    }
    // A queued step takes the slot a finished one freed.
    h.frontend.report_parallel_step_exited("lint", 0);
    h.frontend
        .report_step_interactive_launch(&workflow_step("docs"), "ignored", None);
    h.frontend.report_launch(facts("gemini", "docs"));
    let _io = h.frontend.take_io();
    h.frontend
        .report_parallel_step_dequeued("docs", "ignored", None);
    let done = EffectiveStatus {
        state: ProgramState::Done,
        kind: None,
        progress: None,
        msg: None,
        app: None,
        id: None,
    };
    h.frontend.report_agent_status("build", Some(&done));

    let events = h.drain();
    let launches = step_launches(&events);
    let shown: Vec<(Option<&str>, Option<&str>)> = launches
        .iter()
        .map(|l| (l.facts.step.as_deref(), label(l)))
        .collect();
    assert_eq!(
        shown,
        vec![
            (Some("build"), Some("claude")),
            (Some("lint"), Some("codex")),
            (Some("docs"), Some("gemini")),
        ]
    );
    assert!(launches
        .iter()
        .all(|l| l.facts.runtime == Some(RuntimeKind::AppleContainers)));
    assert!(
        sequential_launches(&events).is_empty(),
        "group steps never replace the backbone"
    );
    let id_of = |step: &str| {
        launches
            .iter()
            .find(|l| l.facts.step.as_deref() == Some(step))
            .unwrap()
            .launch_id
    };
    // Every follow-up quotes the launch it belongs to.
    for event in &events {
        match event {
            ContainerSlotEvent::ContainerName {
                step_name,
                launch_id,
                ..
            }
            | ContainerSlotEvent::Reported {
                step_name,
                launch_id,
                ..
            } => assert_eq!(*launch_id, id_of(step_name)),
            ContainerSlotEvent::Exited {
                step_name,
                launch_id,
            } => assert_eq!(*launch_id, Some(id_of(step_name))),
            _ => {}
        }
    }
    assert!(events.iter().any(|e| matches!(
        e,
        ContainerSlotEvent::Reported { status: Some(s), .. } if s.state == ProgramState::Done
    )));
}

#[test]
fn a_phase_step_names_its_title_and_runtime_and_no_agent() {
    let mut h = Harness::new("exec workflow example.toml");
    h.drain();
    // Interactive setup step: the engine announces it, its container
    // factory publishes the runtime, the window opens when the PTY is taken.
    h.frontend
        .on_phase_step_started(PhaseKind::Setup, "run_shell: install");
    h.frontend.report_launch(
        LaunchFacts::phase_step(PhaseKind::Setup, "run_shell: install")
            .on_runtime(Some(RuntimeKind::BuiltinExperimental)),
    );
    assert!(
        h.drain().is_empty(),
        "nothing opens before the step owns the window"
    );
    let _io = h.frontend.take_io();
    h.frontend
        .report_phase_step_container_exited(PhaseKind::Setup, 0);
    h.frontend
        .on_phase_step_completed(PhaseKind::Setup, "run_shell: install");

    // A streamed step that writes nothing never opens a window and leaves
    // nothing behind for the next launch.
    h.frontend
        .on_phase_step_started(PhaseKind::Setup, "run_shell: silent");
    h.frontend.report_launch(LaunchFacts::phase_step(
        PhaseKind::Setup,
        "run_shell: silent",
    ));
    h.frontend
        .on_phase_step_completed(PhaseKind::Setup, "run_shell: silent");
    // A streamed step that writes opens its window at the first line.
    h.frontend
        .on_phase_step_started(PhaseKind::Teardown, "run_shell: verify");
    h.frontend.on_phase_step_output(PhaseKind::Teardown, "ok");
    h.frontend
        .on_phase_step_completed(PhaseKind::Teardown, "run_shell: verify");
    // The next agent step is the agent, not a leftover phase title.
    h.run_sequential_step("implement", Some(agent("claude", None)), "c-1");

    let launches = sequential_launches(&h.drain());
    let subjects: Vec<&LaunchSubject> = launches.iter().map(|l| &l.facts.subject).collect();
    assert_eq!(
        subjects,
        vec![
            &LaunchSubject::Phase {
                title: "[setup] run_shell: install".into()
            },
            &LaunchSubject::Phase {
                title: "[teardown] run_shell: verify".into()
            },
            &agent("claude", None).subject,
        ]
    );
    assert_eq!(
        launches[0].facts.runtime,
        Some(RuntimeKind::BuiltinExperimental)
    );
    assert!(launches[..2]
        .iter()
        .all(|l| l.facts.subject.agent().is_none()));
}

#[test]
fn a_retry_is_a_new_launch_and_late_updates_for_the_old_one_are_rejectable() {
    let mut h = Harness::new("exec workflow example.toml");
    h.drain();
    // Sequential: a lifecycle handle that does not belong to the current
    // launch (here the submit-time one, cloned before either step) still
    // reports after both launches. Its id names no current window. The
    // engine-side old-attempt case (a queued status from a restarted
    // parallel attempt) is covered through the real scheduler fan-in by
    // `engine::workflow::contracts::a_retried_parallel_step_ignores_its_previous_attempts_reports`.
    h.run_sequential_step("build", Some(agent("claude", None)), "c-1");
    let stale = h.feeds.container.clone();
    h.run_sequential_step("build", Some(agent("claude", None)), "c-2");
    stale.running("c-1-late".into());

    // Parallel: the same step name launched twice.
    h.frontend.report_parallel_group_started(&["test".into()]);
    for attempt in ["t-1", "t-2"] {
        h.frontend
            .report_step_interactive_launch(&workflow_step("test"), "codex", None);
        h.frontend
            .report_launch(agent("codex", None).for_step("test"));
        h.frontend
            .report_parallel_step_launched("test", "codex", None);
        h.frontend.report_parallel_step_container("test", attempt);
        if attempt == "t-1" {
            h.frontend.report_parallel_step_exited("test", 1);
        }
    }

    // A consumer that keeps each window's current launch and drops updates
    // quoting another one (what the TUI and relay do with these ids).
    let events = h.drain();
    let mut backbone: Option<LaunchId> = None;
    let mut test_slot: Option<LaunchId> = None;
    let mut accepted_names = Vec::new();
    let mut rejected_names = Vec::new();
    for event in &events {
        match event {
            ContainerSlotEvent::SequentialLaunched { launch, .. } => {
                backbone = Some(launch.launch_id)
            }
            ContainerSlotEvent::Launched { launch, .. } => test_slot = Some(launch.launch_id),
            ContainerSlotEvent::SequentialRunning {
                launch_id,
                container_name,
            } => {
                if Some(*launch_id) == backbone {
                    accepted_names.push(container_name.clone());
                } else {
                    rejected_names.push(container_name.clone());
                }
            }
            ContainerSlotEvent::ContainerName {
                launch_id,
                container_name,
                ..
            } => {
                assert_eq!(Some(*launch_id), test_slot, "stamped with its own launch");
                accepted_names.push(container_name.clone());
            }
            _ => {}
        }
    }
    assert_eq!(accepted_names, vec!["c-1", "c-2", "t-1", "t-2"]);
    assert_eq!(rejected_names, vec!["c-1-late"]);
    let retried: Vec<LaunchId> = step_launches(&events).iter().map(|l| l.launch_id).collect();
    assert_eq!(retried.len(), 2);
    assert_ne!(
        retried[0], retried[1],
        "a retry never reuses the old launch"
    );
}
