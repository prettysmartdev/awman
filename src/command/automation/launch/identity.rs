//! The native session identity of a headless run, stored when it is seen.

use super::HeadlessRun;
use crate::data::automation::{AutomationState, StatusSource, StatusSupport};
use crate::data::automation_records::DeliveryPhase;
use crate::data::error::DataError;
use crate::data::execution_event::EventPayload;
use crate::data::settings_profile::NativeSessionId;

impl HeadlessRun {
    /// Store the identity the provider reported and announce it. It proves
    /// that the task was delivered, so a run that is lost afterwards ends
    /// `execution_lost` with this identity instead of `delivery_unknown`.
    ///
    /// Called when the identity is seen, and again by the finish for a run
    /// that ended first: a stored identity is neither written nor announced
    /// a second time.
    pub fn observe_identity(&mut self, id: &NativeSessionId) -> Result<(), DataError> {
        if self.snapshot.native_session_id.as_ref() == Some(id) {
            return Ok(());
        }
        let store = &self.host.store;
        let execution_id = self.snapshot.execution_id.clone();
        let mut next = self.snapshot.clone();
        next.revision += 1;
        next.native_session_id = Some(id.clone());
        next.state = AutomationState::Working;
        next.status_support = StatusSupport::Full;
        next.status_source = StatusSource::Native;
        next.status_reason = None;
        // The delivery first: a crash between the writes must never leave a
        // stored identity on a turn that still reads as undelivered.
        store.mark_delivery(
            &self.turn.turn_id,
            DeliveryPhase::Acknowledged,
            &execution_id,
        )?;
        store.transition_execution(self.snapshot.revision, &next, None)?;
        self.snapshot = next;
        store.observe_turn(
            &self.turn.turn_id,
            &execution_id,
            Some(id),
            None,
            Some(chrono::Utc::now()),
        )?;
        self.emit(EventPayload::AgentIdentity {
            execution_id: execution_id.clone(),
            native_session_id: id.clone(),
        });
        self.emit(EventPayload::AgentTurnStarted {
            request_id: self.turn.request_id,
            execution_id,
            turn_id: self.turn.turn_id.clone(),
            native_session_id: Some(id.clone()),
            native_turn_id: None,
            status_support: StatusSupport::Full,
            status_source: StatusSource::Native,
        });
        Ok(())
    }
}
