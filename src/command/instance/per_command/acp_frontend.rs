//! The TUI [`AcpFrontend`] for single-command ACP launches (`chat`, `exec
//! prompt` with `agents.launchMode=acp`). Layer 2 glue only: it renders updates
//! and diagnostics as plain status lines and owns no business logic.

use crate::command::instance::frontend::InstanceCommandFrontend;
use crate::data::message::UserMessageSink;
use crate::engine::acp::{AcpFrontend, PermissionDecision, PermissionRequest, SessionUpdate};

// The command frontend is the portable ACP boundary for single-command
// launches. It renders updates as plain summary lines (never raw JSON) and
// — crucially — FAILS CLOSED on permission requests. `AcpSession` only calls `request_permission` when
// neither `--yolo` nor `--auto` is active, so a request reaching this stub is
// by definition a run the user did NOT ask to auto-approve; approving it here
// would silently grant a tool call with no prompt. Deny instead.
impl AcpFrontend for InstanceCommandFrontend {
    fn render_update(&mut self, update: SessionUpdate) {
        self.messages
            .info(crate::engine::acp::protocol::summarize_update(&update));
    }

    fn report_diagnostic(&mut self, message: crate::data::message::UserMessage) {
        self.write_message(message);
    }

    fn request_permission(&mut self, _request: PermissionRequest) -> PermissionDecision {
        PermissionDecision::Cancelled
    }

    fn next_prompt(&mut self) -> Option<String> {
        None
    }
}
