//! Status for one attached terminal connection. Repaints are never reports:
//! only ordered history/live output and authoritative automation state count.
use std::time::Instant;

use crate::data::automation::{AutomationState, StatusSource};
use crate::data::automation_records::AutomationSnapshot;
use crate::data::ids::ExecutionId;
use crate::data::program_status::{BlockedKind, EffectiveStatus, ProgramState};
use crate::data::terminal::TerminalFrame;
use crate::engine::agent_runtime::program_status::{
    Osc7501Scanner, ProgramStatusTracker, ReportedGate,
};

#[derive(Default)]
pub struct TerminalStatusFeed {
    scanner: Osc7501Scanner,
    tracker: ProgramStatusTracker,
    gate: ReportedGate,
    automation: Option<AutomationSnapshot>,
}

impl TerminalStatusFeed {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe before output filtering, without forwarding any bytes or
    /// answering feature queries. A new connection always starts unknown.
    pub fn observe(&mut self, frame: &TerminalFrame, now: Instant) {
        match frame {
            TerminalFrame::History { bytes, .. } | TerminalFrame::Output { bytes } => {
                for event in self.scanner.feed(bytes).events {
                    self.tracker.apply(&event, now);
                }
            }
            TerminalFrame::Lagged => self.reset(),
            TerminalFrame::AutomationState { snapshot } => {
                if let Some(previous) = &self.automation {
                    if previous.execution_id == snapshot.execution_id
                        && previous.revision > snapshot.revision
                    {
                        return;
                    }
                    if previous.execution_id != snapshot.execution_id
                        || previous.status_source != snapshot.status_source
                    {
                        self.reset();
                    }
                }
                self.automation = Some((**snapshot).clone());
            }
            TerminalFrame::ExecutionReplaced { execution_id, .. } => {
                if self.execution_id() != Some(execution_id) {
                    self.reset();
                }
            }
            _ => {}
        }
    }

    fn execution_id(&self) -> Option<&ExecutionId> {
        self.automation.as_ref().map(|s| &s.execution_id)
    }

    fn reset(&mut self) {
        self.scanner = Osc7501Scanner::new();
        self.tracker.reset();
        self.automation = None;
        // Keep the publication gate so an earlier report is explicitly cleared.
    }

    /// Outer Some means publish, inner None clears. Poll even without new
    /// output so the existing debounce cannot strand a final clear/report.
    pub fn poll(&mut self, now: Instant) -> Option<Option<EffectiveStatus>> {
        let effective = match &self.automation {
            Some(snapshot) if snapshot.status_source == StatusSource::Native => {
                native_status(snapshot)
            }
            _ => self.tracker.effective(),
        };
        self.gate.next(now, effective.as_ref())
    }
}

/// Native automation already decides readiness and blocked state. Project
/// those facts, never infer a state from prose or terminal screen contents.
fn native_status(snapshot: &AutomationSnapshot) -> Option<EffectiveStatus> {
    let (state, kind) = match snapshot.state {
        AutomationState::Ready => (ProgramState::Idle, None),
        AutomationState::Submitting | AutomationState::Working => (ProgramState::Working, None),
        AutomationState::BlockedAuth => (ProgramState::Blocked, Some(BlockedKind::Auth)),
        AutomationState::BlockedPermission => {
            (ProgramState::Blocked, Some(BlockedKind::Permission))
        }
        AutomationState::BlockedInput => (ProgramState::Blocked, Some(BlockedKind::Question)),
        _ => return None,
    };
    Some(EffectiveStatus {
        state,
        kind,
        progress: None,
        msg: None,
        app: None,
        id: None,
    })
}
