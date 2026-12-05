//! Frontend delegation for a portable ACP session UI.

use crate::engine::acp::protocol::{PermissionDecision, PermissionRequest, SessionUpdate};

/// Presentation and input needed by an ACP session.
///
/// The ACP driver intentionally calls no concrete CLI, TUI, or command type;
/// this trait is the complete portable UI boundary.
pub trait AcpFrontend: Send {
    fn render_update(&mut self, update: SessionUpdate);
    /// Agent stderr and protocol warnings, in order. Presented where the
    /// frontend shows status, never written to the host process's stderr.
    fn report_diagnostic(&mut self, message: crate::data::message::UserMessage);
    fn request_permission(&mut self, request: PermissionRequest) -> PermissionDecision;
    fn next_prompt(&mut self) -> Option<String>;
}
