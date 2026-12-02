//! `UserMessage` and `UserMessageSink` — Layer 0.
//!
//! Plain message types and sink traits with no dependencies, importable by
//! every layer (notably `engine::issue`, which reports GitHub fetch progress).
//! All engines write status messages to the user through a `UserMessageSink`.
//! Layer 3 implements one sink per concrete frontend type. The CLI sink queues
//! while a PTY-bound container owns the terminal and replays after the
//! container releases it; TUI and API sinks render live and treat
//! `replay_queued` as a no-op.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMessage {
    pub level: MessageLevel,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageLevel {
    Info,
    Warning,
    Error,
    Success,
}

/// A sink for awman-authored status messages displayed in the awman UI, NOT
/// inside a container's terminal window. Defined by Layer 0; implemented by
/// Layer 3.
pub trait UserMessageSink: Send + Sync {
    /// Write a message immediately if the output device is available, or queue
    /// it for later replay.
    fn write_message(&mut self, msg: UserMessage);

    /// Drain queued messages (no-op for sinks that render live). Idempotent.
    fn replay_queued(&mut self);

    /// Sanitized execution-owned recovery projection. Observer implementations only render.
    fn report_auth_recovery(
        &mut self,
        snapshot: &crate::data::auth_recovery::AuthRecoverySnapshot,
    ) {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: crate::data::auth_recovery::recovery_status_text(snapshot),
        });
    }

    /// A stale image's rebuild failed and the session keeps its previous
    /// image (WI 0163). Event frontends override this to post the structured
    /// `image_stale` event; every other sink shows its text as a warning.
    /// Wrapping sinks must forward it.
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        let text = crate::data::execution_event::EventPayload::ImageStale(warning.clone())
            .to_plain_text()
            .unwrap_or_default();
        self.write_message(UserMessage {
            level: MessageLevel::Warning,
            text,
        });
    }

    fn info(&mut self, text: impl Into<String>)
    where
        Self: Sized,
    {
        self.write_message(UserMessage {
            level: MessageLevel::Info,
            text: text.into(),
        });
    }

    fn warning(&mut self, text: impl Into<String>)
    where
        Self: Sized,
    {
        self.write_message(UserMessage {
            level: MessageLevel::Warning,
            text: text.into(),
        });
    }

    fn error_msg(&mut self, text: impl Into<String>)
    where
        Self: Sized,
    {
        self.write_message(UserMessage {
            level: MessageLevel::Error,
            text: text.into(),
        });
    }

    fn success(&mut self, text: impl Into<String>)
    where
        Self: Sized,
    {
        self.write_message(UserMessage {
            level: MessageLevel::Success,
            text: text.into(),
        });
    }
}

/// Forward a shared, mutex-guarded sink to the sink it wraps.
///
/// Layer 2 shares one frontend between an engine and an execution factory as
/// `Arc<Mutex<Box<dyn …>>>`; this impl (with the matching ones on
/// `WorkflowFrontend` and `AgentFrontend`) lets that handle be passed to the
/// engine directly, instead of each command hand-writing a forwarding proxy
/// that can silently drop a method to its trait default (F-36).
impl<S: UserMessageSink + ?Sized> UserMessageSink for std::sync::Arc<std::sync::Mutex<Box<S>>> {
    fn write_message(&mut self, msg: UserMessage) {
        self.lock().unwrap().write_message(msg);
    }

    fn replay_queued(&mut self) {
        self.lock().unwrap().replay_queued();
    }

    fn report_auth_recovery(
        &mut self,
        snapshot: &crate::data::auth_recovery::AuthRecoverySnapshot,
    ) {
        self.lock().unwrap().report_auth_recovery(snapshot);
    }
    fn report_image_stale(&mut self, warning: &crate::data::execution_event::ImageStaleWarning) {
        self.lock().unwrap().report_image_stale(warning);
    }
}

/// Test/utility sink that records every message passed to it. Used by engine
/// unit tests in 0067 and by the CLI when it queues during PTY ownership.
#[derive(Debug, Default)]
pub struct RecordingMessageSink {
    queue: Vec<UserMessage>,
    replayed: Vec<UserMessage>,
}

impl RecordingMessageSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Currently-queued (not-yet-replayed) messages.
    pub fn queued(&self) -> &[UserMessage] {
        &self.queue
    }

    /// Messages that have been drained via `replay_queued`.
    pub fn replayed(&self) -> &[UserMessage] {
        &self.replayed
    }

    /// All messages ever written, in insertion order.
    pub fn all(&self) -> Vec<UserMessage> {
        let mut v = self.replayed.clone();
        v.extend_from_slice(&self.queue);
        v
    }
}

impl UserMessageSink for RecordingMessageSink {
    fn write_message(&mut self, msg: UserMessage) {
        self.queue.push(msg);
    }

    fn replay_queued(&mut self) {
        self.replayed.append(&mut self.queue);
    }
}

/// A sink that writes messages straight to stderr, prefixed like the rest of
/// awman's stderr output. Used where a message must stay visible but no
/// frontend is available to hold it — notably the ACP client's reader task,
/// which surfaces protocol warnings and agent stderr from a detached tokio task
/// (a `RecordingMessageSink` there would buffer into a `Vec` nobody ever reads,
/// silently swallowing every "ignoring malformed line" / "ACP agent stderr"
/// warning in production).
#[derive(Debug, Default)]
pub struct StderrMessageSink;

impl StderrMessageSink {
    pub fn new() -> Self {
        Self
    }
}

impl UserMessageSink for StderrMessageSink {
    fn write_message(&mut self, msg: UserMessage) {
        let prefix = match msg.level {
            MessageLevel::Warning => "awman warning: ",
            MessageLevel::Error => "awman error: ",
            MessageLevel::Info | MessageLevel::Success => "awman: ",
        };
        eprintln!("{prefix}{}", msg.text);
    }

    fn replay_queued(&mut self) {}
}
