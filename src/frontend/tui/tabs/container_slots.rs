//! Container-slot lifecycle: slot creation/eviction, the parallel-group
//! shared-event queue, PTY output draining, and Ctrl-S slot cycling.

use super::*;
use std::sync::atomic::Ordering;

impl Tab {
    /// Number of active (non-exited) container slots. `1` for plain
    /// containerized commands, `N` during a parallel workflow group, `0`
    /// while nothing containerized runs.
    pub fn active_slot_count(&self) -> usize {
        self.container_slots.len()
    }

    /// Whether the tab is showing more than one container. Ctrl-S slot
    /// switching only activates here.
    pub fn has_multiple_slots(&self) -> bool {
        self.container_slots.len() > 1
    }

    /// Whether the container overlay is currently covering the execution
    /// window: a slot exists and the display is Maximized. Minimized shows
    /// every slot as a status bar (no overlay); Hidden shows nothing. Key
    /// routing, mouse routing, and the execution-window renderer must all
    /// agree with `render_frame` on this.
    pub fn container_overlay_active(&self) -> bool {
        self.container_window_state == ContainerWindowState::Maximized
            && !self.container_slots.is_empty()
    }

    /// Mutable access to the currently-focused container slot. `None` while
    /// nothing containerized is running.
    pub fn focused_slot_mut(&mut self) -> Option<&mut ContainerSlot> {
        self.container_slots.get_mut(self.focused_slot_idx)
    }

    /// Immutable counterpart to [`focused_slot_mut`](Self::focused_slot_mut).
    pub fn focused_slot(&self) -> Option<&ContainerSlot> {
        self.container_slots.get(self.focused_slot_idx)
    }

    /// The focused window when it shows a parallel step (a step slot has a
    /// non-empty `step_name`; the sequential backbone's is empty).
    fn focused_step_slot_idx(&self) -> Option<usize> {
        self.focused_slot()
            .filter(|slot| !slot.step_name.is_empty())
            .map(|_| self.focused_slot_idx)
    }

    /// The countdown the on-screen agent's dialog shows: the focused
    /// parallel step's own, else the tab's sequential one. A step's
    /// countdown only shows while its window is maximized (minimized bars
    /// carry their own), and never once the user dismissed it.
    pub fn on_screen_countdown(&self) -> Option<YoloState> {
        match self.focused_step_slot_idx() {
            Some(idx) => {
                let slot = &self.container_slots[idx];
                if !self.container_overlay_active() || slot.yolo_dismissed {
                    return None;
                }
                slot.yolo_state.lock().ok().and_then(|g| g.clone())
            }
            None if self.yolo_dismissed => None,
            None => self.shared.yolo_state.lock().ok().and_then(|g| g.clone()),
        }
    }

    /// Esc or Ctrl-W on the countdown dialog: cancel the on-screen agent's
    /// countdown — and only that one; background agents keep theirs — and
    /// keep its dialog closed while Layer 2 acknowledges.
    pub fn dismiss_on_screen_countdown(&mut self) {
        if self.on_screen_countdown().is_none() {
            return;
        }
        match self.focused_step_slot_idx() {
            Some(idx) => {
                let slot = &mut self.container_slots[idx];
                slot.yolo_cancel_flag.store(true, Ordering::Relaxed);
                slot.yolo_dismissed = true;
            }
            None => {
                self.yolo_dismissed_state = self.on_screen_countdown();
                self.shared.yolo_cancel_flag.store(true, Ordering::Relaxed);
                self.yolo_dismissed = true;
            }
        }
    }

    /// A dismissed sequential countdown is forgotten once it has ended, so
    /// the next one shows — also when this view never saw it end (a remote
    /// viewer reconnecting into the next countdown): a countdown of another
    /// kind or step, or with more time left than the dismissed one had, is a
    /// new one.
    pub fn settle_countdown_dismissal(&mut self) {
        if !self.yolo_dismissed {
            return;
        }
        let current = self.shared.yolo_state.lock().ok().and_then(|g| g.clone());
        let ended = match (&current, &self.yolo_dismissed_state) {
            (None, _) => true,
            (Some(now), Some(then)) => {
                now.kind != then.kind
                    || now.step_name != then.step_name
                    || now.remaining_secs > then.remaining_secs
            }
            (Some(_), None) => false,
        };
        if ended {
            self.yolo_dismissed = false;
            self.yolo_dismissed_state = None;
        }
    }

    /// Drain the shared parallel-slot event queue and update `container_slots`
    /// accordingly (WI-0096 §12). Events are processed in the order the engine
    /// emitted them, so an "exited then dequeued" pair in the same tick evicts
    /// the old slot before adding the new one — keeping the net slot count
    /// correct.
    pub fn drain_container_slot_events(&mut self) {
        let events: Vec<ContainerSlotEvent> = match self.shared.container.events.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return,
        };
        for event in events {
            self.apply_container_slot_event(event);
        }
    }

    fn apply_container_slot_event(&mut self, event: ContainerSlotEvent) {
        match event {
            ContainerSlotEvent::SequentialLaunched { launch, io } => {
                let scrollback = self.session.effective_config().scrollback_lines();
                // A dismissal belongs to the execution whose countdown the
                // user dismissed; the new launch's countdowns show.
                self.yolo_dismissed = false;
                self.yolo_dismissed_state = None;
                // The backbone can be dormant while a parallel group is visible.
                let target = if self.dormant_slots.is_empty() {
                    self.container_slots
                        .first_mut()
                        .filter(|slot| slot.step_name.is_empty())
                } else {
                    self.dormant_slots.first_mut()
                };
                match target {
                    Some(slot) => {
                        // The new launch replaces identity, metadata, status
                        // and I/O as one unit; only the window's grid size
                        // carries over. Nothing describing the previous
                        // launch survives.
                        let (rows, cols) = slot.vt100_parser.screen().size();
                        *slot = ContainerSlot::new(String::new(), launch, scrollback);
                        slot.vt100_parser.screen_mut().set_size(rows, cols);
                        let _ = io.resize_tx.send((cols, rows));
                        slot.bind_io(io);
                    }
                    None => {
                        // No backbone window (it was retired, or a viewer
                        // adopted a run without one): the launch opens its
                        // own at the head of the tab.
                        let mut slot = ContainerSlot::new(String::new(), launch, scrollback);
                        if let Some(area) = self.container_inner_area {
                            slot.vt100_parser
                                .screen_mut()
                                .set_size(area.height, area.width);
                            let _ = io.resize_tx.send((area.width, area.height));
                        }
                        slot.bind_io(io);
                        self.container_slots.insert(0, slot);
                    }
                }
                if self.dormant_slots.is_empty() {
                    self.focused_slot_idx = 0;
                    self.container_scroll_offset = 0;
                    self.container_rendered = false;
                    self.mouse_selection = None;
                    self.last_container_summary = None;
                    self.suppress_container_auto_open = false;
                    self.stuck = false;
                }
            }
            ContainerSlotEvent::SequentialRunning {
                launch_id,
                container_name,
            } => {
                if let Some(slot) = self.backbone_mut(launch_id) {
                    slot.set_runtime_name(container_name);
                }
            }
            ContainerSlotEvent::SequentialExited {
                launch_id,
                exit_code,
            } => {
                if self.dormant_slots.is_empty()
                    && self
                        .container_slots
                        .first()
                        .is_some_and(|slot| slot.launch_id() == launch_id)
                {
                    self.drain_slot_bytes();
                    self.close_container_overlay(exit_code);
                    self.suppress_container_auto_open = true;
                }
            }
            ContainerSlotEvent::SequentialRetired { launch_id } => {
                self.retire_backbone(launch_id);
            }
            ContainerSlotEvent::EngineAttached {
                launch_id,
                requests,
                stuck,
            } => {
                // The request channel controls the whole workflow, even when
                // its originating container has been replaced. This queue is
                // already isolated per command; only stuck events are scoped
                // to a particular launch.
                if let Some(requests) = requests {
                    self.engine_tx = Some(requests);
                }
                if let Some(slot) = self.backbone_mut(launch_id) {
                    if stuck.is_some() {
                        slot.stuck_rx = stuck;
                    }
                }
            }
            ContainerSlotEvent::SequentialReported { launch_id, status } => {
                if let Some(slot) = self.backbone_mut(launch_id) {
                    slot.set_program_status(status);
                }
            }
            ContainerSlotEvent::LaunchDescribed { launch } => {
                // Facts for a launch whose window is already bound (the
                // submit-time slot). Whichever slot shows that launch, live
                // or dormant, takes them; a description of a launch no slot
                // shows any more is dropped.
                if let Some(slot) = self
                    .container_slots
                    .iter_mut()
                    .chain(self.dormant_slots.iter_mut())
                    .find(|slot| slot.launch_id() == launch.launch_id)
                {
                    slot.describe(launch);
                }
            }
            ContainerSlotEvent::AttachedExited {
                step_name,
                launch_id,
            } => {
                // Only the attach that ended is evicted, never a re-attach
                // that took over the same step name.
                if self.step_slot_mut(&step_name, launch_id).is_some() {
                    self.evict_slot(&step_name);
                }
            }
            ContainerSlotEvent::GroupStarted => {
                // Stash the sequential backbone slot(s) for the duration of
                // the group. Their stdout receivers must stay alive: later
                // sequential steps send through the same persistent channel.
                self.dormant_slots.append(&mut self.container_slots);
                self.focused_slot_idx = 0;
                // Evict any lingering summary bar (e.g. killed leader or the
                // previous group's last exited container) and unblock
                // auto-open so the first output from the new group's
                // containers immediately maximizes the window.
                self.last_container_summary = None;
                self.suppress_container_auto_open = false;
            }
            ContainerSlotEvent::Launched { launch, io } => {
                // A step slot is keyed by the step its launch names.
                let step_name = launch.facts.step.clone().unwrap_or_default();
                let existing = self
                    .container_slots
                    .iter()
                    .position(|s| s.step_name == step_name);
                if let Some(pos) = existing {
                    if self.container_slots[pos].launch_id() == launch.launch_id {
                        return; // the same launch, announced again
                    }
                }
                let scrollback = self.session.effective_config().scrollback_lines();
                let mut slot = ContainerSlot::new(step_name, launch, scrollback);
                if let Some(io) = io {
                    slot.bind_io(io);
                }
                // Size the fresh 80x24 parser to the real overlay dimensions
                // immediately and push the size to the container's PTY, so
                // the agent never lays out against the default grid. The
                // per-tick sync in `tick_all_tabs` keeps it correct after.
                let size = self
                    .container_inner_area
                    .map(|r| (r.width, r.height))
                    .or_else(|| {
                        crossterm::terminal::size().ok().map(|(tc, tr)| {
                            let sidebar = crate::frontend::tui::git_sidebar::sidebar_width(
                                tc,
                                self.git_sidebar_state,
                            );
                            crate::frontend::tui::event_loop::compute_container_inner_size(
                                tc.saturating_sub(sidebar),
                                tr,
                            )
                        })
                    });
                if let Some((cols, rows)) = size {
                    slot.vt100_parser.screen_mut().set_size(rows, cols);
                    if let Some(ref tx) = slot.container_resize_tx {
                        let _ = tx.send((cols, rows));
                    }
                }
                if let Some(pos) = existing {
                    // A newer launch under the same step name (a retry or a
                    // re-attach) takes the window over in place.
                    self.container_slots[pos] = slot;
                } else {
                    self.container_slots.push(slot);
                }
            }
            ContainerSlotEvent::ContainerName {
                step_name,
                launch_id,
                container_name,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.set_runtime_name(container_name);
                    self.suppress_container_auto_open = false;
                }
            }
            ContainerSlotEvent::Exited {
                step_name,
                launch_id: None,
            } => self.evict_slot(&step_name),
            ContainerSlotEvent::Exited {
                step_name,
                launch_id: Some(launch_id),
            } => {
                if self.step_slot_mut(&step_name, launch_id).is_some() {
                    self.evict_slot(&step_name);
                }
            }
            ContainerSlotEvent::Reported {
                step_name,
                launch_id,
                status,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.set_program_status(status);
                }
            }
            ContainerSlotEvent::Stuck {
                step_name,
                launch_id,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.stuck = true;
                }
            }
            ContainerSlotEvent::Unstuck {
                step_name,
                launch_id,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.stuck = false;
                }
            }
            ContainerSlotEvent::CountdownKind {
                step_name,
                launch_id,
                kind,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.countdown_kind = kind;
                }
            }
            ContainerSlotEvent::YoloStarted {
                step_name,
                launch_id,
                cancel_flag,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.yolo_mode = true;
                    slot.yolo_cancel_flag = cancel_flag;
                    slot.yolo_dismissed = false;
                }
            }
            ContainerSlotEvent::YoloTick {
                step_name,
                launch_id,
                remaining_secs,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    let kind = slot.countdown_kind;
                    if let Ok(mut guard) = slot.yolo_state.lock() {
                        *guard = Some(YoloState {
                            generation: 0,
                            step_name,
                            remaining_secs,
                            kind,
                        });
                    }
                }
            }
            ContainerSlotEvent::YoloFinished {
                step_name,
                launch_id,
            } => {
                if let Some(slot) = self.step_slot_mut(&step_name, launch_id) {
                    slot.yolo_mode = false;
                    slot.yolo_dismissed = false;
                    if let Ok(mut guard) = slot.yolo_state.lock() {
                        *guard = None;
                    }
                }
            }
            ContainerSlotEvent::GroupFinished => {
                // Drop the group's slots and restore the sequential backbone
                // so the next sequential step's output (sent through the
                // persistent command-level channel) has a slot to land in.
                self.container_slots.clear();
                self.container_slots.append(&mut self.dormant_slots);
                self.focused_slot_idx = 0;
            }
        }
    }

    /// Drain pending PTY output from every slot into its vt100 parser.
    ///
    /// Auto-opens the container overlay to Maximized the first time bytes
    /// arrive so the user sees the PTY output immediately without having to
    /// manually cycle with Ctrl+M.
    ///
    /// Lifecycle events install fresh sequential parsers and I/O before this
    /// drain, so one launch cannot feed bytes into another launch's parser.
    pub fn drain_container_output(&mut self) {
        let received_any = self.drain_slot_bytes();
        if received_any
            && !self.suppress_container_auto_open
            && self.container_window_state == ContainerWindowState::Hidden
        {
            self.container_window_state = ContainerWindowState::Maximized;
        }
    }

    /// Feed every slot's pending PTY bytes into its parser. Touches neither
    /// lifecycle events nor window state, so the exit path can flush a dead
    /// container's tail before the next launch replaces its channels.
    pub(super) fn drain_slot_bytes(&mut self) -> bool {
        let mut received_any = false;
        for slot in &mut self.container_slots {
            let Some(rx) = slot.container_stdout_rx.as_mut() else {
                continue;
            };
            while let Ok(bytes) = rx.try_recv() {
                let filtered = slot.alt_stripper.strip(&bytes);
                if let Some(on) = filtered.alt_screen {
                    slot.agent_alt_screen = on;
                }
                if let Some(on) = filtered.alternate_scroll {
                    slot.agent_alternate_scroll = on;
                }
                slot.region_scroll
                    .process(&mut slot.vt100_parser, &filtered.bytes);
                slot.last_output_at = Instant::now();
                received_any = true;
            }
        }
        received_any
    }

    /// The step slot named `step_name`, only while it still shows the launch
    /// `launch_id`. Defensive identity check: Layer 2 stamps every
    /// step-keyed update with its launch, so a late update from an earlier
    /// launch under the same step name (a retry, a re-attach) finds nothing.
    fn step_slot_mut(
        &mut self,
        step_name: &str,
        launch_id: LaunchId,
    ) -> Option<&mut ContainerSlot> {
        self.container_slots
            .iter_mut()
            .find(|s| s.step_name == step_name)
            .filter(|s| s.launch_id() == launch_id)
    }

    fn backbone_mut(&mut self, launch_id: LaunchId) -> Option<&mut ContainerSlot> {
        let slots = if self.dormant_slots.is_empty() {
            &mut self.container_slots
        } else {
            &mut self.dormant_slots
        };
        slots
            .first_mut()
            .filter(|slot| slot.launch_id() == launch_id)
    }

    /// Remove the slot for `step_name` with NO grey summary bar (WI-0096 §12)
    /// and recompute `focused_slot_idx`: if a slot before the focused one is
    /// removed, shift the index down; if the focused slot itself exits, advance
    /// to the next live slot (wrapping). When no slots remain, reset the index
    /// and let the container window go Hidden.
    fn evict_slot(&mut self, step_name: &str) {
        if let Some(pos) = self
            .container_slots
            .iter()
            .position(|s| s.step_name == step_name)
        {
            self.evict_slot_at(pos);
        }
    }

    /// Remove the backbone window showing `launch_id`, live or dormant, with
    /// no summary bar. A backbone showing another launch stays.
    fn retire_backbone(&mut self, launch_id: LaunchId) {
        if !self.dormant_slots.is_empty() {
            if self
                .dormant_slots
                .first()
                .is_some_and(|slot| slot.launch_id() == launch_id)
            {
                self.dormant_slots.remove(0);
            }
            return;
        }
        if self
            .container_slots
            .first()
            .is_some_and(|slot| slot.step_name.is_empty() && slot.launch_id() == launch_id)
        {
            self.evict_slot_at(0);
        }
    }

    fn evict_slot_at(&mut self, pos: usize) {
        self.container_slots.remove(pos);
        let len = self.container_slots.len();
        if len == 0 {
            self.focused_slot_idx = 0;
            self.container_window_state = ContainerWindowState::Hidden;
            return;
        }
        if pos < self.focused_slot_idx {
            self.focused_slot_idx -= 1;
        } else if pos == self.focused_slot_idx {
            // Removing shifts the next live slot into `pos`; wrap if it was the
            // last slot.
            if self.focused_slot_idx >= len {
                self.focused_slot_idx = 0;
            }
        }
    }

    /// Advance `focused_slot_idx` to the next active slot (WI-0096 §6, Ctrl-S).
    /// No-op with zero or one slot. Returns the newly-focused slot's resize
    /// sender (if any) so the caller can push the current terminal size to it.
    pub fn cycle_focused_slot(&mut self) {
        if self.container_slots.len() <= 1 {
            return;
        }
        self.focused_slot_idx = (self.focused_slot_idx + 1) % self.container_slots.len();
        self.mouse_selection = None;
        // The scrollback offset belongs to the overlay's current content;
        // start the rotated-in slot at its live view.
        self.container_scroll_offset = 0;
        // Un-minimize so the rotated container becomes visible.
        if self.container_window_state == ContainerWindowState::Minimized {
            self.container_window_state = ContainerWindowState::Maximized;
        }
    }

    /// Install a fresh single container slot for a newly-spawned command,
    /// replacing any previous slots. The slot shows `launch` — the
    /// submitted command's first launch, exactly as Layer 2 handed it over
    /// (usually still unknown until the command describes it). The parser is
    /// sized to `cols`x`rows` (the computed overlay inner size); I/O channels
    /// are attached by the caller via [`focused_slot_mut`](Self::focused_slot_mut).
    ///
    /// This is the N==1 case of the unified slot model: a plain containerized
    /// command is simply a one-slot group.
    pub fn start_container(
        &mut self,
        launch: LaunchMetadata,
        container_name: String,
        cols: u16,
        rows: u16,
    ) {
        self.container_scroll_offset = 0;
        self.container_rendered = false;
        self.last_container_summary = None;
        self.mouse_selection = None;
        let scrollback = self.session.effective_config().scrollback_lines();
        let mut slot = ContainerSlot::new(String::new(), launch, scrollback);
        slot.vt100_parser.screen_mut().set_size(rows, cols);
        slot.set_runtime_name(container_name);
        self.container_slots.clear();
        self.dormant_slots.clear();
        self.focused_slot_idx = 0;
        self.container_slots.push(slot);
    }

    /// Drop every container slot (active and dormant) and the command result
    /// channel. Called when the command task is over in any way — the tab
    /// returns to the no-container state.
    pub(super) fn clear_container_slots(&mut self) {
        self.container_slots.clear();
        self.dormant_slots.clear();
        self.focused_slot_idx = 0;
        self.command_result_rx = None;
        self.shared.container = ContainerLifecycle::default();
        self.engine_tx = None;
    }

    /// Tear down an attach session's view of a tab (WI 0110), leaving every
    /// container running.
    ///
    /// Unlike [`clear_container_slots`](Self::clear_container_slots) this is
    /// *not* "the command is over": nothing here signals, kills, or waits on a
    /// container. It drops the local view — slots, queued slot events, the
    /// workflow snapshot, the summary bar — and re-arms
    /// `suppress_container_auto_open` so a slot event still in flight cannot
    /// immediately reopen the overlay the user just left.
    pub fn end_attach_session(&mut self) {
        self.container_slots.clear();
        self.dormant_slots.clear();
        self.focused_slot_idx = 0;
        self.last_container_summary = None;
        self.container_window_state = ContainerWindowState::Hidden;
        self.suppress_container_auto_open = true;
        self.execution_phase = ExecutionPhase::Idle;
        self.shared.detach();
        self.engine_tx = None;
        self.last_workflow_invocation_id = None;
        self.workflow_overview_scroll_offset = 0;
        self.workflow_overview_hscroll_offset = 0;
        self.workflow_overview_hscroll_follow = true;
        self.workflow_overview_state = WorkflowOverviewState::Minimized;
        self.last_overview_rect = None;
        self.last_overview_hlayout = None;
        self.mouse_selection = None;
        self.container_scroll_offset = 0;
        self.container_inner_area = None;
    }
}
