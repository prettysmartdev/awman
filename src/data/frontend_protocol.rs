//! The local awman.frontend.v1 JSON contract and bounded, sequenced codec.
use crate::data::{
    annotations::Annotations,
    dialog::{DialogRequest, DialogResponse},
    ids::{DialogId, FrontendId, InstanceId, TabId},
    instance_snapshot::{InstanceDelta, InstanceSnapshot, SlotId},
    message::MessageLevel,
    program_status::EffectiveStatus,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

pub const FRONTEND_SUBPROTOCOL: &str = "awman.frontend.v1";
/// Encoded size of one WebSocket text frame, inclusive. A larger frame from a
/// frontend is refused. A larger engine frame is never sent: the daemon logs
/// and drops it, and the frontend catches up from a snapshot.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
/// The most free text or raw bytes the engine puts in one frame. JSON escaping
/// can make text six times longer, which still fits MAX_FRAME_BYTES.
pub const FRAME_PAYLOAD_BYTES: usize = 128 * 1024;
/// Payload target per `SnapshotChunk` so the envelope stays under MAX_FRAME_BYTES.
pub const SNAPSHOT_CHUNK_BYTES: usize = 768 * 1024;
pub const PRIMARY_RECONNECT_GRACE: Duration = Duration::from_secs(2);
pub const RECONNECT_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
pub const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(1);
pub type Seq = u64; // first frame of each direction is seq 1

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendKindWire {
    Tui,
    Cli,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendRole {
    Primary,
    Secondary,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewScope {
    Tab(TabId),
    All,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
} // the agent-window PTY size (D8)

/// The frontend's full environment. `Debug` prints only the variable count; never logged.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloEnv(BTreeMap<String, String>);

/// What a frontend may do once admitted. Fixed at admission.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrontendAccess {
    /// Full workflow control within the role's and scope's limits.
    #[default]
    Control,
    /// Inspect only: no frame below is accepted, no grant is requested.
    ReadOnly,
}

impl FrontendAccess {
    fn is_control(&self) -> bool {
        *self == Self::Control
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    #[serde(default, skip_serializing_if = "FrontendAccess::is_control")]
    pub access: FrontendAccess,
    pub protocol: String, // must equal FRONTEND_SUBPROTOCOL
    pub build: String,    // frontend's awman version string
    pub kind: FrontendKindWire,
    pub role: FrontendRole,
    pub annotations: Annotations,
    #[serde(default)]
    pub cwd: PathBuf,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: HelloEnv,
    pub term_size: TermSize,
    #[serde(default)]
    pub stdin_is_tty: bool,
    #[serde(default)]
    pub stdout_is_tty: bool,
    pub view: Option<ViewScope>,    // Secondary only
    pub resume: Option<FrontendId>, // reconnect within PRIMARY_RECONNECT_GRACE
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabKindWire {
    #[default]
    Normal,
    /// The Squad dashboard tab only; Squad task tabs are `Normal`.
    #[serde(alias = "squad")]
    Dashboard,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupSpawn {
    #[default]
    None,
    Ready,
    AgentsStatusWatch,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTabOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<uuid::Uuid>,
    pub kind: TabKindWire,
    pub label: Option<String>,
    pub annotations: Annotations,
    pub startup: StartupSpawn,
    /// Legacy: only the removed web client sent this to open a picked
    /// lease's workspace. Accepted for wire compatibility and ignored.
    #[serde(default)]
    pub lease_id: Option<String>,
    /// Open the tab in a named project (WI 0045). Absent = Default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<OpenTabProject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum SubmitInput {
    Lease { lease_id: String, args: Vec<String> },
    CommandBox { raw: String },
    Argv { args: Vec<String> },
} // D3
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum WorkflowRequestWire {
    OpenControlBoard {
        step_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch_id: Option<crate::data::launch_metadata::LaunchId>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // Keep the typed dialog answer in the existing wire envelope.
pub enum FrontendFrame {
    WorkerQueue {
        request_id: u64,
        tab_id: TabId,
        request: crate::data::worker::queue::QueueRequest,
    },
    Hello(Hello),
    OpenTab {
        dir: PathBuf,
        options: OpenTabOptions,
    },
    CloseTab {
        tab_id: TabId,
    },
    FocusTab {
        tab_id: TabId,
    }, // active-tab hint only
    Submit {
        tab_id: TabId,
        input: SubmitInput,
        pty_size: TermSize,
    },
    DialogResponse {
        dialog_id: DialogId,
        response: DialogResponse,
    },
    Cancel {
        tab_id: TabId,
        repeat: bool,
    }, // repeat = second Ctrl-C
    CancelCountdown {
        tab_id: TabId,
        step_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation: Option<u64>,
    },
    WorkflowRequest {
        tab_id: TabId,
        request: WorkflowRequestWire,
    },
    Activity {
        tab_id: TabId,
        /// Focused parallel step, if activity was in a parallel slot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_name: Option<String>,
    }, // user typed/scrolled; coalesced ≤ 1/s per focused step
    Resize(TermSize),
    UiRequest(UiRequest),
    Quit,
    /// Acknowledge capabilities the daemon advertised in `Welcome`.
    Capabilities {
        capabilities: Vec<String>,
    },
    /// A project operation (needs the `projects` capability).
    Project {
        request_id: uuid::Uuid,
        request: ProjectRequest,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerWindowStateWire {
    Hidden,
    Minimized,
    Maximized,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum UiRequest {
    OpenTab {
        dir: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<uuid::Uuid>,
    },
    NextTab,
    PrevTab,
    CloseTab {
        tab_id: TabId,
    },
    SetContainerWindow {
        tab_id: TabId,
        slot_id: SlotId,
        state: ContainerWindowStateWire,
    },
    OpenOverview {
        tab_id: TabId,
    },
    FocusWorkflowWindow {
        tab_id: TabId,
    },
    FocusWork {
        target_id: String,
    }, // task_… | cmd_… | lease_… (0158)
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiOutcome {
    pub claimed_by_host: bool,
    pub claimed_by: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum AnsweredBy {
    Frontend { frontend_id: FrontendId },
    Api,
    Engine,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorWire {
    pub code: String,
    pub message: String,
    /// `CommandError::details` of the failure, when it has structured detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandResultWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation: Option<crate::data::automation_records::CommandAutomationResult>,
    pub exit_code: i32,
    pub outcome: Option<serde_json::Value>,
    pub error: Option<ErrorWire>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum DetachReasonWire {
    Quit,
    EngineDisabled,
    InstanceEnded,
    Replaced,
    DaemonShutdown,
    ProtocolError { detail: String },
}

// Wire frames are decoded once and moved, never stored in bulk; boxing the
// snapshot/delta payloads would only add indirection to the codec.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineFrame {
    WorkerQueue {
        request_id: u64,
        reply: crate::data::worker::queue::QueueReply,
    },
    CommandBytes {
        tab_id: TabId,
        stream: OutputStream,
        #[serde(with = "crate::data::terminal::base64_bytes")]
        bytes: Vec<u8>,
    },
    Welcome {
        frontend_id: FrontendId,
        instance_id: InstanceId,
        protocol: String,
        build: String,
        role: FrontendRole,
        /// Optional features this daemon supports (WI 0045).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        capabilities: Vec<String>,
    },
    Snapshot(InstanceSnapshot), // when it fits
    SnapshotChunk {
        chunk: u32,
        of: u32,
        #[serde(with = "crate::data::terminal::base64_bytes")]
        bytes: Vec<u8>,
    },
    Delta(InstanceDelta),
    /// Ordered state updates for frontends that negotiate state_sequence.
    SequencedDelta {
        state_seq: u64,
        delta: InstanceDelta,
    },
    CommandOutput {
        tab_id: TabId,
        stream: OutputStream,
        level: MessageLevel,
        text: String,
    },
    CommandFinished {
        tab_id: TabId,
        result: CommandResultWire,
    },
    DialogRequest {
        dialog_id: DialogId,
        tab_id: TabId,
        request: DialogRequest,
    },
    DialogClosed {
        dialog_id: DialogId,
        answered_by: AnsweredBy,
    },
    ProgramStatus {
        tab_id: TabId,
        slot_id: SlotId,
        status: Option<EffectiveStatus>,
    },
    Notice {
        level: MessageLevel,
        text: String,
    },
    UiAck {
        request_seq: Seq,
        outcome: UiOutcome,
    },
    Detach(DetachReasonWire),
    /// The answer to `FrontendFrame::Project`, sent only to its sender.
    ProjectResult {
        request_id: uuid::Uuid,
        result: ProjectResult,
    },
}

/// `{ "seq": n, "type": …, … }` — seq is flattened beside the frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope<F> {
    pub seq: Seq,
    #[serde(flatten)]
    pub frame: F,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    #[error("frame of {bytes} bytes exceeds {max}")]
    Oversized { bytes: usize, max: usize },
    #[error("malformed frame: {0}")]
    Malformed(String),
    #[error("unknown frame type `{0}`")]
    UnknownType(String),
    #[error("out-of-order frame: expected seq {expected}, got {got}")]
    OutOfOrder { expected: Seq, got: Seq },
    #[error("wrong protocol `{offered}`; this awman speaks {FRONTEND_SUBPROTOCOL}")]
    WrongProtocol { offered: String },
    #[error("snapshot chunk {chunk} of {of} does not continue the current snapshot")]
    SnapshotChunkMismatch { chunk: u32, of: u32 },
    #[error("snapshot larger than {0} bytes")]
    SnapshotTooLarge(usize),
    /// A hello that uses a removed part of the contract. The message is a
    /// fixed, user-facing explanation and never echoes frame content.
    #[error("{0}")]
    Retired(&'static str),
}

/// Refusal for a hello with `kind: "web"`: the web frontend was removed.
pub const RETIRED_WEB_KIND: &str =
    "the web frontend kind is no longer supported; the web app was removed";
/// Refusal for a hello that names a launch context. `"launch_context": null`,
/// which older TUI and CLI clients still send, is accepted and ignored.
pub const RETIRED_LAUNCH_CONTEXT: &str = "launch contexts were removed with the web app";

/// Per-connection, per-direction sequencing and size enforcement. Pure.
impl HelloEnv {
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self(
            pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn names(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
    pub fn into_inner(self) -> BTreeMap<String, String> {
        self.0
    }
}
impl std::fmt::Debug for HelloEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HelloEnv(<{} variables redacted>)", self.len())
    }
}
impl std::fmt::Debug for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hello")
            .field("protocol", &self.protocol)
            .field("build", &self.build)
            .field("kind", &self.kind)
            .field("role", &self.role)
            .field("annotations", &self.annotations)
            .field("cwd", &self.cwd)
            .field("argv", &self.argv)
            .field("env", &self.env)
            .field("term_size", &self.term_size)
            .field("stdin_is_tty", &self.stdin_is_tty)
            .field("stdout_is_tty", &self.stdout_is_tty)
            .field("view", &self.view)
            .field("resume", &self.resume)
            .finish()
    }
}
impl UiRequest {
    pub fn name(&self) -> &'static str {
        match self {
            Self::OpenTab { .. } => "open_tab",
            Self::NextTab => "next_tab",
            Self::PrevTab => "prev_tab",
            Self::CloseTab { .. } => "close_tab",
            Self::SetContainerWindow { .. } => "set_container_window",
            Self::OpenOverview { .. } => "open_overview",
            Self::FocusWorkflowWindow { .. } => "focus_workflow_window",
            Self::FocusWork { .. } => "focus_work",
        }
    }
    pub fn parse_name(s: &str) -> Option<&'static str> {
        match s {
            "open_tab" => Some("open_tab"),
            "next_tab" => Some("next_tab"),
            "prev_tab" => Some("prev_tab"),
            "close_tab" => Some("close_tab"),
            "set_container_window" => Some("set_container_window"),
            "open_overview" => Some("open_overview"),
            "focus_workflow_window" => Some("focus_workflow_window"),
            "focus_work" => Some("focus_work"),
            _ => None,
        }
    }
}
impl UiOutcome {
    pub fn unclaimed() -> Self {
        Self::default()
    }
    pub fn claimed(by: &str) -> Self {
        Self {
            claimed_by_host: true,
            claimed_by: Some(by.into()),
            detail: None,
        }
    }
}
impl DetachReasonWire {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::EngineDisabled => "engine disabled",
            Self::InstanceEnded => "instance ended",
            Self::Replaced => "replaced",
            Self::DaemonShutdown => "daemon shutdown",
            Self::ProtocolError { .. } => "protocol error",
        }
    }
}

/// Each connection owns one codec. Invalid frames leave both counters untouched.
#[derive(Debug)]
pub struct Codec {
    next_out: Seq,
    expect_in: Seq,
}
impl Default for Codec {
    fn default() -> Self {
        Self::new()
    }
}
impl Codec {
    pub fn new() -> Self {
        Self {
            next_out: 1,
            expect_in: 1,
        }
    }
    pub fn last_sent(&self) -> Seq {
        self.next_out - 1
    }
    pub fn encode<F: Serialize>(&mut self, frame: &F) -> Result<String, ProtocolError> {
        let next = self
            .next_out
            .checked_add(1)
            .ok_or_else(|| ProtocolError::Malformed("sequence exhausted".into()))?;
        let text = serde_json::to_string(&Envelope {
            seq: self.next_out,
            frame,
        })
        .map_err(|e| ProtocolError::Malformed(e.to_string()))?;
        check_size(text.len())?;
        self.next_out = next;
        Ok(text)
    }
    pub fn decode<F: DeserializeOwned>(&mut self, text: &str) -> Result<(Seq, F), ProtocolError> {
        check_size(text.len())?;
        // Deserialize once. Inspect only the envelope and protocol, never log the env payload.
        let mut value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| ProtocolError::Malformed(e.to_string()))?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| ProtocolError::Malformed("expected an object".into()))?;
        let seq = object
            .remove("seq")
            .and_then(|n| n.as_u64())
            .ok_or_else(|| ProtocolError::Malformed("missing or invalid seq".into()))?;
        let kind = object
            .get("type")
            .and_then(|t| t.as_str())
            .ok_or_else(|| ProtocolError::Malformed("missing or invalid type".into()))?
            .to_owned();
        if seq != self.expect_in {
            return Err(ProtocolError::OutOfOrder {
                expected: self.expect_in,
                got: seq,
            });
        }
        let next = seq
            .checked_add(1)
            .ok_or_else(|| ProtocolError::Malformed("sequence exhausted".into()))?;
        if kind == "hello" {
            if let Some(offered) = object.get("protocol").and_then(|p| p.as_str()) {
                if offered != FRONTEND_SUBPROTOCOL {
                    return Err(ProtocolError::WrongProtocol {
                        offered: offered.into(),
                    });
                }
            }
            // WI 0156: the web client was the only sender of these fields.
            // Refuse them clearly, before admission; tolerate the legacy
            // `"launch_context": null` that older thin clients serialize.
            if object.get("kind").and_then(|k| k.as_str()) == Some("web") {
                return Err(ProtocolError::Retired(RETIRED_WEB_KIND));
            }
            match object.remove("launch_context") {
                None | Some(serde_json::Value::Null) => {}
                Some(_) => return Err(ProtocolError::Retired(RETIRED_LAUNCH_CONTEXT)),
            }
        }
        let frame = serde_json::from_value(value).map_err(|e| {
            if e.to_string().starts_with("unknown variant") {
                ProtocolError::UnknownType(kind)
            } else {
                ProtocolError::Malformed(e.to_string())
            }
        })?;
        self.expect_in = next;
        Ok((seq, frame))
    }
}
fn check_size(bytes: usize) -> Result<(), ProtocolError> {
    if bytes > MAX_FRAME_BYTES {
        Err(ProtocolError::Oversized {
            bytes,
            max: MAX_FRAME_BYTES,
        })
    } else {
        Ok(())
    }
}

/// Bound the complete reassembled snapshot independently of the individual frame cap.
pub const MAX_SNAPSHOT_BYTES: usize = 64 * 1024 * 1024;
pub fn chunk_snapshot(snapshot: &InstanceSnapshot) -> Result<Vec<EngineFrame>, ProtocolError> {
    let bytes =
        serde_json::to_vec(snapshot).map_err(|e| ProtocolError::Malformed(e.to_string()))?;
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return Err(ProtocolError::SnapshotTooLarge(MAX_SNAPSHOT_BYTES));
    }
    let frame = EngineFrame::Snapshot(snapshot.clone());
    // Allow for the largest seq, rather than the first seq of a fresh connection.
    let encoded = serde_json::to_vec(&Envelope {
        seq: Seq::MAX,
        frame: &frame,
    })
    .map_err(|e| ProtocolError::Malformed(e.to_string()))?;
    if encoded.len() <= MAX_FRAME_BYTES {
        return Ok(vec![frame]);
    }
    // Base64 expands 768 KiB to exactly 1 MiB. Reserve space for the envelope.
    let payload = SNAPSHOT_CHUNK_BYTES - 256;
    let of = bytes.len().div_ceil(payload) as u32;
    Ok(bytes
        .chunks(payload)
        .enumerate()
        .map(|(chunk, bytes)| EngineFrame::SnapshotChunk {
            chunk: chunk as u32,
            of,
            bytes: bytes.to_vec(),
        })
        .collect())
}
#[derive(Debug, Default)]
pub struct SnapshotAssembler {
    next: u32,
    of: u32,
    buffer: Vec<u8>,
}
impl SnapshotAssembler {
    pub fn push(
        &mut self,
        chunk: u32,
        of: u32,
        bytes: &[u8],
    ) -> Result<Option<InstanceSnapshot>, ProtocolError> {
        if of == 0 || chunk >= of || chunk != self.next || (self.next != 0 && of != self.of) {
            return Err(ProtocolError::SnapshotChunkMismatch { chunk, of });
        }
        if bytes.is_empty()
            || bytes.len() > SNAPSHOT_CHUNK_BYTES
            || of as usize > MAX_SNAPSHOT_BYTES
            || self.buffer.len().saturating_add(bytes.len()) > MAX_SNAPSHOT_BYTES
        {
            return Err(ProtocolError::SnapshotTooLarge(MAX_SNAPSHOT_BYTES));
        }
        self.of = of;
        self.buffer.extend_from_slice(bytes);
        self.next += 1;
        if self.next == of {
            let result = serde_json::from_slice(&self.buffer)
                .map_err(|e| ProtocolError::Malformed(e.to_string()));
            *self = Self::default();
            result.map(Some)
        } else {
            Ok(None)
        }
    }
}

// ─── Projects (WI 0045) ─────────────────────────────────────────────────────
//
// Negotiation: a legacy-shaped `Hello` never carries capabilities. The daemon
// lists what it supports in `Welcome.capabilities`; a frontend that wants the
// project contract answers with `FrontendFrame::Capabilities`. Only then does
// the daemon send `InstanceDelta::Projects`, named-project tabs and
// `EngineFrame::ProjectResult` to it. A frontend that never acknowledges sees
// a coherent Default-only instance.

/// Frontend/daemon capability: project projection, frames and tabs.
pub const PROJECTS_CAPABILITY: &str = "projects";
/// Capabilities an engine host advertises in `Welcome`.
pub const LAUNCH_METADATA_CAPABILITY: &str = "launch_metadata";
pub const OPEN_REQUEST_CAPABILITY: &str = "open_request_id";
pub const STATE_SEQUENCE_CAPABILITY: &str = "state_sequence";
pub const ENGINE_FRONTEND_CAPABILITIES: &[&str] = &[
    PROJECTS_CAPABILITY,
    LAUNCH_METADATA_CAPABILITY,
    STATE_SEQUENCE_CAPABILITY,
    OPEN_REQUEST_CAPABILITY,
];

/// `OpenTabOptions.project`: open the tab inside a named project. The host
/// derives the directory from the binding; `OpenTab.dir` is ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTabProject {
    pub project_id: crate::data::project::ProjectId,
    /// Defaults to the project's primary binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<crate::data::project::RepoBindingId>,
    /// Relative subdirectory of the chosen binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepoDraftSourceWire {
    Local {
        path: PathBuf,
    },
    Remote {
        repo_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDraftWire {
    /// Suggested from the root's basename when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub source: RepoDraftSourceWire,
    /// Required when a local path lies inside (but is not) a Git root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_scope: Option<crate::data::project::BindingMountScope>,
}
/// Everything the creation wizard collects. Frontends keep it on error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDraftWire {
    pub name: String,
    pub repos: Vec<RepoDraftWire>,
    /// Index into `repos` of the default primary.
    #[serde(default)]
    pub primary: usize,
    #[serde(default)]
    pub setup_source: crate::data::project::SetupSource,
    /// Only applied when project-owned setup is selected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "edit", rename_all = "snake_case")]
pub enum ProjectEditWire {
    Rename {
        name: String,
    },
    AddRepo {
        repo: RepoDraftWire,
    },
    RemoveRepo {
        repo: crate::data::project::RepoBindingId,
    },
    SetPrimary {
        repo: crate::data::project::RepoBindingId,
    },
    SetSetupSource {
        source: crate::data::project::SetupSource,
    },
}
/// Which wizard input an issue is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "index", rename_all = "snake_case")]
pub enum ProjectFieldWire {
    Name,
    Repo(usize),
    Slug(usize),
    Primary,
    SetupSource,
    DefaultAgent,
    General,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectIssueWire {
    pub code: crate::data::project::ProjectErrorCode,
    pub field: ProjectFieldWire,
    pub message: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPreviewWire {
    pub slug: String,
    /// Display path of the canonical root (or the remote URL).
    pub root: String,
    pub mount_scope: crate::data::project::BindingMountScope,
    pub guest_path: String,
    pub is_git: bool,
    pub is_primary: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPreviewWire {
    pub dir_name: String,
    /// Where the project will be created (display).
    pub project_dir: String,
    pub repos: Vec<RepoPreviewWire>,
    pub setup_source: crate::data::project::SetupSource,
    /// The primary repo root or the project folder (display).
    pub setup_origin: String,
    pub requirements: crate::data::project::SetupRequirements,
    /// The primary repo cannot supply the setup; offer project-owned.
    pub offer_project_setup: bool,
    /// Project-owned setup: offer the Dockerfile refresh agent after create.
    pub offer_refresh_audit: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectValidationWire {
    pub ok: bool,
    #[serde(default)]
    pub issues: Vec<ProjectIssueWire>,
    #[serde(default)]
    pub preview: Option<ProjectPreviewWire>,
}
/// One stored project as a caller may see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectViewWire {
    pub id: crate::data::project::ProjectId,
    pub name: String,
    pub dir_name: String,
    /// Display path of the project folder.
    pub project_dir: String,
    pub status: crate::data::instance_snapshot::ProjectEntryStatus,
    /// The config revision every mutation must name.
    pub revision: String,
    pub setup_source: crate::data::project::SetupSource,
    pub primary_repo_id: crate::data::project::RepoBindingId,
    pub repos: Vec<crate::data::instance_snapshot::ProjectRepoView>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectListWire {
    pub projects: Vec<ProjectViewWire>,
    #[serde(default)]
    pub malformed: Vec<crate::data::instance_snapshot::MalformedProjectView>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectNextStep {
    /// Offer to open the project's first tab.
    FirstTab,
    /// Offer the Dockerfile refresh agent (`project setup --audit`).
    RefreshAudit,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ProjectRequest {
    List,
    Validate {
        draft: ProjectDraftWire,
    },
    Create {
        draft: ProjectDraftWire,
    },
    Edit {
        project_id: crate::data::project::ProjectId,
        revision: String,
        edit: ProjectEditWire,
    },
    Approve {
        project_id: crate::data::project::ProjectId,
        revision: String,
    },
    Delete {
        project_id: crate::data::project::ProjectId,
        revision: String,
    },
    /// Instance state: select a project (`None` = Default).
    Select {
        #[serde(default)]
        project_id: Option<crate::data::project::ProjectId>,
    },
    Close {
        project_id: crate::data::project::ProjectId,
    },
    Reorder {
        order: Vec<crate::data::project::ProjectId>,
    },
    /// WI 0118: what the project editor shows before any change.
    EditorOpen {
        project_id: crate::data::project::ProjectId,
    },
    /// WI 0118: validate one whole candidate; writes nothing.
    EditorPreview {
        project_id: crate::data::project::ProjectId,
        candidate: crate::data::project::ProjectEditorCandidate,
    },
    /// WI 0118: commit one whole candidate against its opening revision, or
    /// nothing.
    EditorSave {
        project_id: crate::data::project::ProjectId,
        candidate: crate::data::project::ProjectEditorCandidate,
    },
    /// WI 0118: the binding diff a local owner reviews before `Approve`.
    ApprovalReview {
        project_id: crate::data::project::ProjectId,
    },
}
impl ProjectRequest {
    /// Whether the request changes projects or instance state. Observers
    /// (every secondary frontend) may send only non-mutating requests.
    pub fn is_mutation(&self) -> bool {
        !matches!(
            self,
            Self::List
                | Self::Validate { .. }
                | Self::EditorOpen { .. }
                | Self::EditorPreview { .. }
                | Self::ApprovalReview { .. }
        )
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Validate { .. } => "validate",
            Self::Create { .. } => "create",
            Self::Edit { .. } => "edit",
            Self::Approve { .. } => "approve",
            Self::Delete { .. } => "delete",
            Self::Select { .. } => "select",
            Self::Close { .. } => "close",
            Self::Reorder { .. } => "reorder",
            Self::EditorOpen { .. } => "editor_open",
            Self::EditorPreview { .. } => "editor_preview",
            Self::EditorSave { .. } => "editor_save",
            Self::ApprovalReview { .. } => "approval_review",
        }
    }
    /// Whether only the local owner may send this request at all. An API
    /// key is refused before Layer 2 runs.
    pub fn refused_for_api_keys(&self) -> bool {
        matches!(
            self,
            Self::Create { .. }
                | Self::Edit { .. }
                | Self::Approve { .. }
                | Self::Delete { .. }
                | Self::EditorSave { .. }
                | Self::ApprovalReview { .. }
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectResponse {
    List {
        projects: ProjectListWire,
    },
    Validation {
        validation: ProjectValidationWire,
    },
    Project {
        project: ProjectViewWire,
        /// What the frontend should offer next after `Create`.
        #[serde(default)]
        next: Vec<ProjectNextStep>,
    },
    /// `Select`: the tab to focus (the project's last selected tab).
    Selected {
        #[serde(default)]
        focus_tab: Option<TabId>,
    },
    Done,
    /// WI 0118: `EditorOpen`.
    Editor {
        baseline: Box<crate::data::project::ProjectEditorBaseline>,
    },
    /// WI 0118: `EditorPreview`.
    EditorPreview {
        preview: crate::data::project::ProjectEditorPreview,
    },
    /// WI 0118: `EditorSave`. A correctable refusal is a result, not an
    /// error, so the frontend keeps its draft.
    EditorSave {
        result: crate::data::project::ProjectBatchSave,
    },
    /// WI 0118: `ApprovalReview`.
    ApprovalReview {
        review: Box<crate::data::project::ProjectBindingDiff>,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProjectResult {
    Ok {
        response: ProjectResponse,
    },
    /// The frontend keeps its wizard input and shows `issues` per field.
    Error {
        /// A [`ProjectErrorCode`](crate::data::project::ProjectErrorCode)
        /// spelling, or the code of the command failure that stopped the
        /// request.
        code: String,
        message: String,
        #[serde(default)]
        issues: Vec<ProjectIssueWire>,
    },
}
impl ProjectResult {
    pub fn error(code: crate::data::project::ProjectErrorCode, message: impl Into<String>) -> Self {
        Self::failed(code.as_str(), message)
    }

    /// A request stopped by a failure whose code is `code`.
    pub fn failed(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.into(),
            message: message.into(),
            issues: vec![],
        }
    }
}

impl EngineFrame {
    /// The frame's wire type, and a delta's kind (`delta.workflow`): all a
    /// log may say about a frame. Serializes the frame, so not for every frame.
    pub fn kind(&self) -> String {
        let value = serde_json::to_value(self).unwrap_or_default();
        let delta = &value["delta"];
        match delta.as_str().or_else(|| delta["delta"].as_str()) {
            Some(delta) => format!("delta.{delta}"),
            None => value["type"].as_str().unwrap_or("unknown").to_string(),
        }
    }

    /// For a frame its frontend waits on or cannot get from a snapshot: the
    /// same frame cut down to fit, when the whole one is too large. `None`
    /// for every other frame, whose state a snapshot carries.
    pub fn without_payload(self) -> Option<Self> {
        use crate::data::message::truncate_marked;
        const TOO_LARGE: &str = "the result is too large to send";
        Some(match self {
            // The exit code, error code and (cut) error text survive. A
            // result with no error had an outcome, which cannot be cut, so
            // the command is reported as failed rather than as silent.
            Self::CommandFinished { tab_id, result } => {
                let error = match result.error {
                    Some(mut error) => {
                        truncate_marked(&mut error.message, FRAME_PAYLOAD_BYTES);
                        ErrorWire {
                            details: None,
                            ..error
                        }
                    }
                    None => ErrorWire {
                        code: "result_too_large".into(),
                        message: format!(
                            "the command finished with exit code {}, but {TOO_LARGE}",
                            result.exit_code
                        ),
                        details: None,
                    },
                };
                Self::CommandFinished {
                    tab_id,
                    result: CommandResultWire {
                        automation: None,
                        exit_code: match result.exit_code {
                            0 => 1,
                            code => code,
                        },
                        outcome: None,
                        error: Some(error),
                    },
                }
            }
            Self::Notice { level, mut text } => {
                truncate_marked(&mut text, FRAME_PAYLOAD_BYTES);
                Self::Notice { level, text }
            }
            Self::ProjectResult { request_id, .. } => Self::ProjectResult {
                request_id,
                result: ProjectResult::error(
                    crate::data::project::ProjectErrorCode::ProjectUnavailable,
                    TOO_LARGE,
                ),
            },
            Self::WorkerQueue { request_id, .. } => Self::WorkerQueue {
                request_id,
                reply: crate::data::worker::queue::QueueReply::Error(
                    crate::data::worker::queue::PickError::Failed(TOO_LARGE.into()),
                ),
            },
            Self::UiAck {
                request_seq,
                outcome,
            } => Self::UiAck {
                request_seq,
                outcome: UiOutcome {
                    detail: None,
                    ..outcome
                },
            },
            _ => return None,
        })
    }

    /// The tab a frame is about, if any (see `InstanceDelta::tab_id`).
    pub fn tab_id(&self) -> Option<&TabId> {
        match self {
            Self::CommandBytes { tab_id, .. }
            | Self::CommandOutput { tab_id, .. }
            | Self::CommandFinished { tab_id, .. }
            | Self::DialogRequest { tab_id, .. }
            | Self::ProgramStatus { tab_id, .. } => Some(tab_id),
            Self::Delta(delta) | Self::SequencedDelta { delta, .. } => delta.tab_id(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod retired_hello_tests {
    use super::*;

    fn hello_text(extra: serde_json::Value) -> String {
        let mut hello = serde_json::json!({
            "seq": 1, "type": "hello", "protocol": FRONTEND_SUBPROTOCOL, "build": "old",
            "kind": "tui", "role": "primary", "annotations": {},
            "term_size": {"cols": 80, "rows": 24}, "view": null, "resume": null
        });
        for (key, value) in extra.as_object().unwrap() {
            hello[key] = value.clone();
        }
        hello.to_string()
    }

    /// WI 0156 D5: only the removed web client sent these fields. They are
    /// refused with a fixed reason, before admission, instead of an opaque
    /// decode failure.
    #[test]
    fn a_web_kind_or_a_launch_context_is_refused_with_a_clear_reason() {
        for (extra, reason) in [
            (serde_json::json!({"kind": "web"}), RETIRED_WEB_KIND),
            (
                serde_json::json!({"launch_context": "lc_0190f0c2c0de7000a000000000000000"}),
                RETIRED_LAUNCH_CONTEXT,
            ),
            (
                serde_json::json!({"kind": "web", "launch_context": null}),
                RETIRED_WEB_KIND,
            ),
        ] {
            let error = Codec::new()
                .decode::<FrontendFrame>(&hello_text(extra))
                .unwrap_err();
            assert!(
                matches!(error, ProtocolError::Retired(r) if r == reason),
                "{error}"
            );
            assert!(error.to_string().contains("web app"), "{error}");
        }
    }

    /// Older TUI and CLI thin clients serialize `"launch_context": null`; the
    /// subprotocol stays `awman.frontend.v1` and still admits them.
    #[test]
    fn a_legacy_thin_client_hello_still_decodes() {
        for extra in [
            serde_json::json!({"launch_context": null}),
            serde_json::json!({}),
            serde_json::json!({"kind": "cli", "launch_context": null}),
        ] {
            let (seq, frame) = Codec::new()
                .decode::<FrontendFrame>(&hello_text(extra))
                .unwrap();
            assert_eq!(seq, 1);
            assert!(matches!(frame, FrontendFrame::Hello(_)));
        }
        // Any other unknown hello field is still refused.
        assert!(Codec::new()
            .decode::<FrontendFrame>(&hello_text(serde_json::json!({"capabilities": []})))
            .is_err());
    }
}
