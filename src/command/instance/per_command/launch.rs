//! Launch publication for [`InstanceCommandFrontend`] (WI 0113).
//!
//! Every launch route calls `HasAgentFrontend::report_launch` once, on the
//! line where it holds the resolved agent (or phase title), the transport and
//! the runtime it is about to run on. This module is the one place that pairs
//! those facts with the launch's I/O and a [`LaunchId`] and pushes them into
//! the command's container lifecycle queue — the projection the local TUI and
//! the daemon relay both consume. Nothing here resolves an agent or a runtime,
//! and no launch ever inherits an earlier launch's metadata.

use std::collections::HashMap;

use crate::command::instance::feeds::{ContainerSlotEvent, ContainerSlotIo};
use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata, LaunchSubject};
use crate::data::session::AgentName;
use crate::engine::agent_runtime::frontend::AgentIo;

/// What the command's frontend knows about launches it has not finished
/// announcing, and which launch each parallel step's slot now shows.
#[derive(Default)]
pub(crate) struct LaunchPublisher {
    /// Fresh backbone I/O prepared for the next sequential agent launch
    /// (`report_step_interactive_launch`), announced with that launch's
    /// facts when they arrive.
    prepared: Option<ContainerSlotIo>,
    /// A setup/teardown step's facts, announced when the step first owns
    /// the window: its PTY I/O is taken, or its filtered stream writes a line.
    pending_phase: Option<LaunchFacts>,
    /// Whether the backbone's current launch has been announced or
    /// described. The submit-time slot starts undescribed.
    described: bool,
    /// Parallel steps between `report_step_interactive_launch` and
    /// `report_parallel_step_launched`/`_dequeued`.
    pending_steps: HashMap<String, PendingStepLaunch>,
    /// The launch each parallel step's slot shows now. Step-keyed follow-ups
    /// quote it, so a consumer can drop an update for an older launch.
    step_launches: HashMap<String, LaunchId>,
}

#[derive(Default)]
struct PendingStepLaunch {
    io: Option<ContainerSlotIo>,
    facts: Option<LaunchFacts>,
}

impl LaunchPublisher {
    /// The launch a parallel step's slot shows, when it has one.
    pub(crate) fn step_launch(&self, step_name: &str) -> Option<LaunchId> {
        self.step_launches.get(step_name).copied()
    }

    /// A parallel group starts or ends: nothing pending carries over.
    pub(crate) fn reset_steps(&mut self) {
        self.pending_steps.clear();
        self.step_launches.clear();
    }
}

impl InstanceCommandFrontend {
    /// Publish the facts of the launch the command is about to start.
    pub(crate) fn publish_launch(&mut self, facts: LaunchFacts) {
        if self.is_headless_cli() {
            return;
        }
        if matches!(facts.subject, LaunchSubject::Phase { .. }) {
            // Announced when the step first owns the window.
            self.launches.pending_phase = Some(facts);
            return;
        }
        self.launches.pending_phase = None;
        if self.parallel_group_active {
            if let Some(step) = facts.step.clone() {
                self.launches.pending_steps.entry(step).or_default().facts = Some(facts);
                return;
            }
        }
        if let Some(io) = self.launches.prepared.take() {
            self.announce_sequential(facts, io);
        } else if !self.launches.described && self.container_io.is_some() {
            // The submit-time slot: its I/O is already bound.
            self.launches.described = true;
            self.container
                .describe(LaunchMetadata::new(self.container.launch_id(), facts));
        } else {
            let io = self.fresh_sequential_io();
            self.announce_sequential(facts, io);
        }
    }

    /// Prepare fresh backbone I/O for the next sequential agent launch. The
    /// launch is announced by `publish_launch`, or — when its route never
    /// describes it — as unknown once its I/O is taken or it reports running.
    pub(crate) fn prepare_sequential_launch(&mut self) {
        self.launches.pending_phase = None;
        let io = self.fresh_sequential_io();
        self.launches.prepared = Some(io);
        self.launches.described = false;
    }

    /// Prepare a parallel step's own slot I/O; the step's facts arrive
    /// through `publish_launch` and the slot opens at `open_step_slot`.
    pub(crate) fn prepare_step_launch(&mut self, step_name: &str) {
        let (stdout_tx, stdout_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let (resize_tx, resize_rx) = tokio::sync::mpsc::unbounded_channel::<(u16, u16)>();
        self.container_io = Some(AgentIo {
            stdout: stdout_tx.clone(),
            stderr: stdout_tx,
            stdin_tx: stdin_tx.clone(),
            stdin_rx,
            resize: Some(resize_rx),
            initial_size: Some(self.pty_size.get()),
        });
        // A new attempt starts clean: facts left by an attempt that failed
        // before it opened its slot are not this launch's.
        self.launches.pending_steps.insert(
            step_name.to_string(),
            PendingStepLaunch {
                io: Some(ContainerSlotIo {
                    claim_tx: None,
                    stdout_rx: crate::command::instance::feeds::SlotOutputRx::from(stdout_rx)
                        .logged(&mut self.logs),
                    stdin_tx,
                    resize_tx,
                }),
                facts: None,
            },
        );
    }

    /// Open a parallel step's slot with the facts its launch published. A
    /// launch whose route published none is named by the agent the engine
    /// resolved for the step; its runtime stays unknown.
    pub(crate) fn open_step_slot(&mut self, step_name: &str, agent: &str, model: Option<&str>) {
        let pending = self
            .launches
            .pending_steps
            .remove(step_name)
            .unwrap_or_default();
        let facts = pending
            .facts
            .unwrap_or_else(|| match AgentName::new(agent) {
                Ok(name) => LaunchFacts::agent(name, model.map(str::to_string)).for_step(step_name),
                Err(_) => LaunchFacts::default().for_step(step_name),
            });
        let launch = LaunchMetadata::new(LaunchId::new(), facts);
        self.launches
            .step_launches
            .insert(step_name.to_string(), launch.launch_id);
        self.container.push(ContainerSlotEvent::Launched {
            launch,
            io: pending.io,
        });
    }

    /// Push a follow-up for a parallel step's current launch. Nothing is
    /// pushed for a step that has no slot.
    pub(crate) fn push_step_event(
        &self,
        step_name: &str,
        event: impl FnOnce(String, LaunchId) -> ContainerSlotEvent,
    ) {
        if let Some(launch_id) = self.launches.step_launch(step_name) {
            self.container.push(event(step_name.to_string(), launch_id));
        }
    }

    /// A launch reports its container running before its facts arrived:
    /// announce what is pending (a phase step's facts, or prepared I/O as
    /// unknown) so the container name lands on that launch, never on an
    /// earlier one.
    pub(crate) fn announce_pending_launch(&mut self) {
        if self.is_headless_cli() {
            return;
        }
        if let Some(facts) = self.launches.pending_phase.take() {
            let io = self.fresh_sequential_io();
            self.announce_sequential(facts, io);
        } else if let Some(io) = self.launches.prepared.take() {
            self.announce_sequential(LaunchFacts::default(), io);
        }
    }

    /// The runtime takes the launch's I/O. Anything pending is announced
    /// first; a launch whose route prepared nothing and whose previous I/O
    /// was already taken gets fresh channels, announced as unknown — never
    /// with the previous launch's metadata.
    pub(crate) fn take_launch_io(&mut self) -> AgentIo {
        self.announce_pending_launch();
        if self.container_io.is_none() && !self.is_headless_cli() {
            let io = self.fresh_sequential_io();
            self.announce_sequential(LaunchFacts::default(), io);
        }
        self.container_io
            .take()
            .expect("take_launch_io always leaves I/O to take")
    }

    /// A streamed setup/teardown step wrote its first line: open its window.
    pub(crate) fn open_phase_stream(&mut self) {
        let facts = self.launches.pending_phase.take().unwrap_or_default();
        let mut io = self.fresh_sequential_io();
        // Filtered phase lines have already been recorded by their producer.
        io.stdout_rx.log = None;
        self.announce_sequential(facts, io);
    }

    /// A setup/teardown step ended; facts it never used are dropped.
    pub(crate) fn drop_pending_phase(&mut self) {
        self.launches.pending_phase = None;
    }

    fn announce_sequential(&mut self, facts: LaunchFacts, io: ContainerSlotIo) {
        self.launches.described = true;
        self.container
            .launch(LaunchMetadata::new(LaunchId::new(), facts), io);
    }

    /// A complete set of backbone channels: the engine's ends replace the
    /// frontend's, the presenter's ends are returned for the launch event.
    fn fresh_sequential_io(&mut self) -> ContainerSlotIo {
        let (stdout_tx, stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let (resize_tx, resize_rx) = tokio::sync::mpsc::unbounded_channel();
        self.container_io = Some(AgentIo {
            stdout: stdout_tx.clone(),
            stderr: stdout_tx.clone(),
            stdin_tx: stdin_tx.clone(),
            stdin_rx,
            resize: Some(resize_rx),
            initial_size: Some(self.pty_size.get()),
        });
        self.stdout_tx = stdout_tx;
        ContainerSlotIo {
            claim_tx: None,
            stdout_rx: crate::command::instance::feeds::SlotOutputRx::from(stdout_rx)
                .logged(&mut self.logs),
            stdin_tx,
            resize_tx,
        }
    }
}
