//! Frontend delegation for a portable ACP session UI.

use crate::engine::acp::protocol::{PermissionDecision, PermissionRequest, SessionUpdate};

/// Presentation and input needed by an ACP session.
///
/// The ACP driver intentionally calls no concrete CLI, TUI, or command type;
/// this trait is the complete portable UI boundary. Agent stderr and
/// protocol warnings are user messages, written in order where the frontend
/// shows status and never to the host process's stderr.
///
/// The two input methods are async: the driver races them against the
/// launch's cancellation, so a frontend waiting for the user must never
/// block the executor while it waits.
#[async_trait::async_trait]
pub trait AcpFrontend: crate::data::message::UserMessageSink + Send {
    fn render_update(&mut self, update: SessionUpdate);
    async fn request_permission(&mut self, request: PermissionRequest) -> PermissionDecision;
    async fn next_prompt(&mut self) -> Option<String>;
}
