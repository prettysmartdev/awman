//! Serializable instance state, independent of channels and rendering.
use crate::data::{
    acp_protocol::{PermissionRequest, SessionUpdate},
    annotations::Annotations,
    dialog::DialogRequest,
    frontend_protocol::{FrontendKindWire, FrontendRole, TabKindWire, ViewScope},
    ids::*,
    launch_metadata::{LaunchFacts, LaunchId, LaunchMetadata, LaunchSubject},
    message::MessageLevel,
    program_status::EffectiveStatus,
    session::{AgentHandle, InvocationStatus, SessionId, SessionState, SessionType},
    squad_tabs::SquadTabSetWire,
    workflow_state::{CountdownKind, WorkflowSummary},
};
use awman_time::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

mod optional_base64_bytes {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        bytes: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match bytes {
            Some(bytes) => {
                serializer.serialize_some(&base64::engine::general_purpose::STANDARD.encode(bytes))
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        let encoded = Option::<String>::deserialize(deserializer)?;
        encoded
            .map(|value| {
                base64::engine::general_purpose::STANDARD
                    .decode(value)
                    .map_err(serde::de::Error::custom)
            })
            .transpose()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ExecutionPhase {
    Idle,
    Running { command: String },
    Done { command: String, exit_code: i32 },
    Error { command: String, message: String },
}

impl ExecutionPhase {
    /// The command this phase is about, or `""` when idle.
    ///
    /// Every non-idle variant carries it: by the time a tab polls the
    /// command's result, `refresh_from_session` has usually already moved the
    /// phase from `Running` to `Done`/`Error`, so reading only `Running`
    /// loses the name.
    pub fn command_name(&self) -> &str {
        match self {
            Self::Idle => "",
            Self::Running { command }
            | Self::Done { command, .. }
            | Self::Error { command, .. } => command,
        }
    }

    /// How a session's recorded command reads in the tab bar and the
    /// execution window.
    ///
    /// The phase is a *view* of `SessionState::current_command`, which Layer 2
    /// writes for every frontend (decision Q3, WI 0114 F-22). The TUI used to
    /// keep its own copy and set it in four places, so the tab could disagree
    /// with the session about what was running.
    pub fn of_session_state(state: &SessionState) -> Self {
        let Some(cmd) = state.current_command.as_ref() else {
            return Self::Idle;
        };
        match &cmd.status {
            InvocationStatus::Pending | InvocationStatus::Running => Self::Running {
                command: cmd.subcommand.clone(),
            },
            InvocationStatus::Done => Self::Done {
                command: cmd.subcommand.clone(),
                exit_code: cmd.exit_code.unwrap_or(0),
            },
            InvocationStatus::Error(message) => {
                // An error can quote a subprocess's whole stderr.
                let mut message = message.clone();
                crate::data::message::truncate_marked(
                    &mut message,
                    crate::data::frontend_protocol::FRAME_PAYLOAD_BYTES,
                );
                Self::Error {
                    command: cmd.subcommand.clone(),
                    message,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerWindowState {
    Hidden,
    Minimized,
    Maximized,
}

impl ContainerWindowState {
    pub fn cycle(self) -> Self {
        match self {
            Self::Hidden => Self::Maximized,
            Self::Minimized => Self::Maximized,
            Self::Maximized => Self::Minimized,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct WorkflowViewState {
    pub steps: Vec<WorkflowStepView>,
    pub current_step: Option<String>,
    /// Effective step-concurrency cap for the running workflow (WI-0096 §11),
    /// set by the frontend when the engine reports a parallel group start.
    /// `None` means unlimited — the overview caps parallel rows at the legacy 3
    /// and renders no "queued" markers, so behavior is unchanged.
    pub max_concurrent: Option<usize>,
    /// Each step's agent-reported status label (`blocked: permission`,
    /// `error`, `done`), by step name. Shown under the step box.
    pub reported: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct WorkflowStepView {
    pub name: String,
    pub status: StepViewStatus,
    /// Resolved agent (e.g. `"claude"`) — fed by `report_workflow_progress`.
    pub agent: Option<String>,
    /// Optional resolved model.
    pub model: Option<String>,
    /// Steps this one waits on. Drives the column-grouping in the overview
    /// renderer (steps with the same sorted `depends_on` set sit in the
    /// same topological column).
    pub depends_on: Vec<String>,
    /// Which phase this step belongs to. `Setup`/`Teardown` steps get their
    /// own dedicated first/last column in the overview rather than being
    /// grouped by `depends_on` topology alongside `Agent` steps.
    pub kind: WorkflowStepKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepViewStatus {
    /// Not started.
    Pending,
    /// Executing now.
    Running,
    /// An `on_failure` remediation is running for this step.
    Fixing,
    /// Finished successfully.
    Done,
    /// Finished with a failure.
    Error,
    /// Abandoned before it could finish.
    Cancelled,
    /// Never ran because it was not needed.
    Skipped,
}

impl StepViewStatus {
    /// Whether the step will not run again.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled | Self::Skipped)
    }

    /// How an agent step's Layer 0 state reads.
    pub fn of_step_state(state: &crate::data::workflow_state::StepState) -> Self {
        use crate::data::workflow_state::StepState;
        match state {
            StepState::Pending => Self::Pending,
            StepState::Running { .. } => Self::Running,
            StepState::Succeeded => Self::Done,
            StepState::Failed { .. } => Self::Error,
            StepState::Cancelled => Self::Cancelled,
            StepState::Skipped => Self::Skipped,
        }
    }

    /// How a setup/teardown step's Layer 0 state reads.
    pub fn of_phase_step_status(status: &crate::data::workflow_state::PhaseStepStatus) -> Self {
        use crate::data::workflow_state::PhaseStepStatus;
        match status {
            PhaseStepStatus::Pending => Self::Pending,
            PhaseStepStatus::Running => Self::Running,
            PhaseStepStatus::Succeeded => Self::Done,
            PhaseStepStatus::Failed { .. } => Self::Error,
            PhaseStepStatus::Remediating { .. } => Self::Fixing,
            PhaseStepStatus::Skipped => Self::Skipped,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStepKind {
    /// A `setup:` step, run once before the main workflow steps.
    Setup,
    /// An ordinary workflow step, grouped into columns by `depends_on`.
    Agent,
    /// A `teardown:` step, run once after the main workflow steps.
    Teardown,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct YoloState {
    #[serde(default)]
    pub generation: u64,
    pub step_name: String,
    pub remaining_secs: u64,
    /// Why the countdown runs; selects the dialog and tab wording.
    pub kind: CountdownKind,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct LastContainerSummary {
    pub agent_display_name: String,
    pub container_name: String,
    pub avg_cpu: String,
    pub avg_memory: String,
    pub total_time: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SlotId(pub uuid::Uuid);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLine {
    pub level: MessageLevel,
    pub text: String,
} // was tui::user_message::StatusLogEntry
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitDiffSummaryWire {
    pub branch: Option<String>,
    pub files: Vec<GitFileChangeWire>,
    pub added: u32,
    pub removed: u32,
} // shape: mirror GitDiffSummary's pub fields exactly
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStatsWire {
    pub name: String,
    pub cpu_percent: f64,
    pub memory_mb: f64,
} // shape: mirror AgentStats
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsDashboardWire {
    pub overview: serde_json::Value, /* AgentsOverview is serde (agents status --json) */
    pub watching: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabLabelWire {
    pub text: String,
    pub color: LabelColorWire,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelColorWire {
    Default,
    Running,
    Done,
    Error,
    Stuck,
    Blocked,
    Yolo,
    Remote,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionView {
    pub session_id: SessionId,
    pub session_type: SessionType,
    pub cwd: PathBuf,
    pub git_root: PathBuf,
    pub default_agent: Option<String>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcpSlotWire {
    pub history: Vec<SessionUpdate>,
    pub pending_permission: Option<PermissionRequest>,
}
/// The lifecycle role, independent of whether a workflow group is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotPlacement {
    Sequential,
    Step,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlotSnapshot {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::data::launch_metadata::known_or_default"
    )]
    pub placement: Option<SlotPlacement>,
    pub slot_id: SlotId,
    /// The workflow step a parallel slot runs (its key); for a sequential
    /// setup/teardown slot, its title. Written from `launch`; compatibility
    /// output for older peers, which key and title slots by it.
    pub step_name: String,
    /// Compatibility output derived from `launch`; never read for
    /// presentation (use [`SlotSnapshot::launch_metadata`]).
    pub agent_display_name: String,
    /// Compatibility output derived from `launch`.
    pub model: Option<String>,
    pub container_name: String,
    pub terminal_id: Option<TerminalId>,
    pub acp: Option<AcpSlotWire>,
    pub started_at: DateTime<Utc>,
    pub stats: Option<AgentStatsWire>,
    pub program_status: Option<EffectiveStatus>,
    pub stuck: bool,
    pub countdown_kind: CountdownKind,
    pub yolo: Option<YoloState>,
    /// Compatibility output for older viewers, which require it. Always
    /// written `false` (no supported runtime is sandboxed) and never read:
    /// a received `true` from an older peer is not evidence of a runtime.
    #[serde(default)]
    pub sandboxed: bool,
    /// Compatibility output derived from `launch`.
    pub phase_step_title: Option<String>,
    pub dormant: bool,
    /// What runs in the slot, as the launching command published it. Absent
    /// from an older daemon; read through [`SlotSnapshot::launch_metadata`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<LaunchMetadata>,
}

impl SlotSnapshot {
    /// A newly opened slot for `launch`. The legacy identity fields are
    /// derived here, in one place, for peers that predate `launch`.
    pub fn for_launch(
        slot_id: SlotId,
        launch: LaunchMetadata,
        terminal_id: Option<TerminalId>,
        dormant: bool,
    ) -> Self {
        let facts = &launch.facts;
        let phase_step_title = match &facts.subject {
            LaunchSubject::Phase { title } => Some(title.clone()),
            LaunchSubject::Unknown | LaunchSubject::Agent(_) => None,
        };
        let agent = facts.subject.agent();
        Self {
            placement: None,
            slot_id,
            step_name: phase_step_title
                .clone()
                .or_else(|| facts.step.clone())
                .unwrap_or_default(),
            agent_display_name: facts.subject.label().unwrap_or_default().to_string(),
            model: agent.and_then(|agent| agent.model.clone()),
            container_name: String::new(),
            terminal_id,
            acp: None,
            started_at: Utc::now(),
            stats: None,
            program_status: None,
            stuck: false,
            countdown_kind: CountdownKind::default(),
            yolo: None,
            // No supported runtime is sandboxed; older viewers still read it.
            sandboxed: false,
            phase_step_title,
            dormant,
            launch: Some(launch),
        }
    }

    /// The slot's launch. From an older daemon that did not send one, only
    /// this slot's own recorded name or phase title is used; the runtime and
    /// transport stay unknown (the legacy `sandboxed` flag is not evidence
    /// of a backend).
    pub fn launch_metadata(&self) -> LaunchMetadata {
        if let Some(launch) = &self.launch {
            return launch.clone();
        }
        let subject = match &self.phase_step_title {
            Some(title) => LaunchSubject::Phase {
                title: title.clone(),
            },
            None => LaunchSubject::recorded_agent(&self.agent_display_name, self.model.clone()),
        };
        LaunchMetadata::new(
            LaunchId(self.slot_id.0),
            LaunchFacts {
                subject,
                step: (self.phase_step_title.is_none() && !self.step_name.is_empty())
                    .then(|| self.step_name.clone()),
                ..LaunchFacts::default()
            },
        )
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_request_id: Option<uuid::Uuid>,
    pub tab_id: TabId,
    pub session: SessionView,
    pub kind: TabKindWire,
    pub label: TabLabelWire,
    pub execution_phase: ExecutionPhase,
    pub current_workflow: Option<WorkflowSummary>,
    pub current_container: Option<AgentHandle>,
    pub workflow: Option<WorkflowViewState>,
    pub workflow_invocation_id: Option<uuid::Uuid>,
    pub context_path: Option<PathBuf>,
    pub worktree_path: Option<PathBuf>,
    pub slots: Vec<SlotSnapshot>,
    pub focused_slot: Option<SlotId>,
    pub yolo: Option<YoloState>,
    pub yolo_mode: bool,
    pub stuck: bool,
    pub git_summary: Option<GitDiffSummaryWire>,
    pub status_log: Vec<StatusLine>,
    pub agents_dashboard: Option<AgentsDashboardWire>,
    pub last_container_summary: Option<LastContainerSummary>,
    pub annotations: Annotations,
    /// The tab's project. Absent (legacy payloads included) means Default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<crate::data::project::ProjectId>,
    /// False for a tab no frontend may close (the Squad dashboard). Absent
    /// (legacy payloads included) means closable.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub closable: bool,
    /// False for a tab whose command is supplied by its owner.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub submittable: bool,
    /// Why a non-closable tab cannot be closed; the text frontends show.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_refusal: Option<String>,
    /// Set while the tab is waiting out its close grace period.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing: Option<TabClosingWire>,
}

fn default_true() -> bool {
    true
}
fn is_true(value: &bool) -> bool {
    *value
}

/// Why a run's tab is closing; neutral, not Squad-specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEndWire {
    Completed,
    Failed,
    Cancelled,
    /// The leader verdict said not to run.
    Declined,
}

/// A tab's close grace countdown. `generation` fences a cancel or tick from
/// an earlier countdown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabClosingWire {
    pub reason: RunEndWire,
    pub remaining_secs: u64,
    #[serde(default)]
    pub generation: u64,
}

/// Why a tab cannot be closed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TabCloseRefusal {
    #[error("{reason}")]
    NotClosable { reason: String },
}

/// The one rule every close path asks: a tab marked non-closable refuses,
/// with the tab's own text or a neutral default.
pub fn tab_close_rule(tab: &TabSnapshot) -> Result<(), TabCloseRefusal> {
    close_rule(tab.closable, tab.close_refusal.as_deref())
}

/// [`tab_close_rule`] over a tab's two close facts, for a presenter that
/// holds them outside a snapshot.
pub fn close_rule(closable: bool, refusal: Option<&str>) -> Result<(), TabCloseRefusal> {
    if closable {
        return Ok(());
    }
    Err(TabCloseRefusal::NotClosable {
        reason: refusal.unwrap_or("This tab cannot be closed.").to_string(),
    })
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendSummary {
    pub frontend_id: FrontendId,
    pub kind: FrontendKindWire,
    pub role: FrontendRole,
    pub annotations: Annotations,
    pub connected_at: DateTime<Utc>,
    pub view: Option<ViewScope>,
    pub reconnecting: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingDialog {
    pub dialog_id: DialogId,
    pub tab_id: TabId,
    pub request: DialogRequest,
    pub raised_at: DateTime<Utc>,
}
/// Legacy health field retained for older frontend protocol peers. Current
/// presenters derive health from the dashboard task list and connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SquadHealthWire {
    Unknown,
    #[serde(alias = "stopped")]
    NotRunning,
    Unreachable,
    Failed,
    EnvUnmet,
    Running,
    Healthy,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceSnapshot {
    #[serde(default)]
    pub state_seq: u64,
    pub instance_id: InstanceId,
    pub created_at: DateTime<Utc>,
    pub annotations: Annotations,
    pub primary_frontend_kind: Option<FrontendKindWire>,
    pub frontends: Vec<FrontendSummary>,
    pub tabs: Vec<TabSnapshot>,
    pub active_tab_hint: Option<TabId>,
    pub squad_health: SquadHealthWire,
    pub pending_dialogs: Vec<PendingDialog>,
    pub running_jobs: usize,
    /// Project grouping projection. Absent in legacy payloads: Default only.
    #[serde(default)]
    pub projects: ProjectsProjection,
    /// The Squad tab set. Only the resident Squad instance sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squad: Option<SquadTabSetWire>,
}

// ─── Project grouping projection (WI 0045) ──────────────────────────────────

/// The project strip/sidebar state of one instance. Frontends replace it
/// wholesale whenever `revision` changes. It groups the flat tab list by
/// project without re-indexing it: `ProjectEntry::tabs` lists tab IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectsProjection {
    #[serde(default)]
    pub revision: u64,
    /// False while only Default exists (the TUI hides its sidebar).
    #[serde(default)]
    pub sidebar_visible: bool,
    /// The selected project; `None` = Default.
    #[serde(default)]
    pub selected: Option<crate::data::project::ProjectId>,
    /// Default first, then the instance's open projects in order.
    #[serde(default = "ProjectsProjection::default_entries")]
    pub entries: Vec<ProjectEntry>,
    #[serde(default)]
    pub malformed: Vec<MalformedProjectView>,
    /// The always-present Squad entry. Not in `entries`: it has no
    /// `ProjectId` and no management actions, so project iteration and
    /// `selected` keep their meaning.
    #[serde(default)]
    pub squad: SquadEntry,
}
impl Default for ProjectsProjection {
    fn default() -> Self {
        Self::default_only(vec![], None)
    }
}
impl ProjectsProjection {
    fn default_entries() -> Vec<ProjectEntry> {
        vec![ProjectEntry::default_project(vec![], None, 0)]
    }
    /// The projection of an instance with no named project.
    pub fn default_only(tabs: Vec<TabId>, last_tab: Option<TabId>) -> Self {
        Self {
            revision: 0,
            sidebar_visible: false,
            selected: None,
            entries: vec![ProjectEntry::default_project(tabs, last_tab, 0)],
            malformed: vec![],
            squad: SquadEntry::default(),
        }
    }
    /// Strip entries in display order: Default, named projects, the new
    /// project affordance, then Squad.
    pub fn strip_targets(&self) -> Vec<StripTarget> {
        let mut targets: Vec<StripTarget> = self
            .entries
            .iter()
            .map(|e| match e.id {
                None => StripTarget::Default,
                Some(id) => StripTarget::Named(id),
            })
            .collect();
        targets.push(StripTarget::NewProject);
        targets.push(StripTarget::Squad);
        targets
    }
    pub fn entry(&self, id: Option<crate::data::project::ProjectId>) -> Option<&ProjectEntry> {
        self.entries.iter().find(|e| e.id == id)
    }
    /// The project a tab belongs to (`Some(None)` = Default), when listed.
    pub fn project_of(&self, tab: &TabId) -> Option<Option<crate::data::project::ProjectId>> {
        self.entries
            .iter()
            .find(|e| e.tabs.contains(tab))
            .map(|e| e.id)
    }
}
/// The Squad pseudo-project's strip entry. The engine always emits it with
/// `Unknown` status; a frontend overlays the live status and tabs from its
/// Squad connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquadEntry {
    #[serde(default)]
    pub status: SquadEntryStatus,
    /// Squad tabs in tab-bar order (dashboard first).
    #[serde(default)]
    pub tabs: Vec<TabId>,
    #[serde(default)]
    pub last_tab: Option<TabId>,
    /// Pending dialogs plus stuck tabs among the Squad tabs.
    #[serde(default)]
    pub attention: u32,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SquadEntryStatus {
    #[default]
    Unknown,
    DaemonNotRunning,
    Connecting,
    Connected,
    Disconnected {
        reason: String,
    },
}
/// What the strip's highlight and selection can point at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripTarget {
    Default,
    Named(crate::data::project::ProjectId),
    NewProject,
    Squad,
}
impl StripTarget {
    /// Ctrl-P cycles Default and named projects only.
    pub fn in_ctrl_p_cycle(&self) -> bool {
        matches!(self, Self::Default | Self::Named(_))
    }
    /// Ctrl-E and Ctrl-D apply to named projects only.
    pub fn manageable(&self) -> bool {
        matches!(self, Self::Named(_))
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    /// `None` = Default.
    pub id: Option<crate::data::project::ProjectId>,
    pub name: String,
    /// 1–2 characters, unique within the strip.
    pub abbreviation: String,
    pub status: ProjectEntryStatus,
    /// This project's tabs in tab-bar order.
    #[serde(default)]
    pub tabs: Vec<TabId>,
    #[serde(default)]
    pub last_tab: Option<TabId>,
    /// Pending dialogs plus stuck tabs in this project.
    #[serde(default)]
    pub attention: u32,
    #[serde(default)]
    pub setup_source: Option<crate::data::project::SetupSource>,
    /// Config revision required by mutations.
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default)]
    pub repos: Vec<ProjectRepoView>,
    /// WI 0118: the management actions this frontend may offer for the
    /// project, decided by Layer 2. Empty (and absent on the wire) means
    /// none is available; a frontend never infers one.
    #[serde(
        default,
        skip_serializing_if = "crate::data::project::ProjectActionProjection::is_empty"
    )]
    pub actions: crate::data::project::ProjectActionProjection,
}
impl ProjectEntry {
    pub fn default_project(tabs: Vec<TabId>, last_tab: Option<TabId>, attention: u32) -> Self {
        Self {
            id: None,
            name: crate::data::project::DEFAULT_PROJECT_NAME.into(),
            abbreviation: "D".into(),
            status: ProjectEntryStatus::Ready,
            tabs,
            last_tab,
            attention,
            setup_source: None,
            revision: None,
            repos: vec![],
            actions: Default::default(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProjectEntryStatus {
    Ready,
    NeedsApproval,
    Unavailable {
        code: crate::data::project::ProjectErrorCode,
        message: String,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRepoView {
    pub id: crate::data::project::RepoBindingId,
    pub slug: String,
    /// Display form of the host root (or remote URL); never a mount grant.
    pub root_display: String,
    pub mount_scope: crate::data::project::BindingMountScope,
    pub guest_path: String,
    pub is_primary: bool,
    pub available: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalformedProjectView {
    pub dir_name: String,
    pub code: crate::data::project::ProjectErrorCode,
    pub message: String,
}
/// `GET /v1/engine/instances` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceSummary {
    pub id: InstanceId,
    pub primary_frontend_kind: Option<FrontendKindWire>,
    pub annotations: Annotations,
    pub tab_count: usize,
    pub running_jobs: usize,
    pub created_at: DateTime<Utc>,
    /// True for the resident Squad instance (no primary frontend; it
    /// outlives every attached frontend).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resident: bool,
}
/// `GET /v1/engine/instances/{id}`: one instance with its frontends and tabs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squad: Option<crate::data::squad_tabs::SquadTabSetWire>,
    #[serde(flatten)]
    pub summary: InstanceSummary,
    pub frontends: Vec<FrontendSummary>,
    pub tabs: Vec<TabSnapshot>,
}
/// The result of answering a pending dialog. The first answer wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DialogAnswerOutcome {
    Answered,
    /// Someone answered first (`409 dialog_answered`).
    AlreadyAnswered {
        by: crate::data::frontend_protocol::AnsweredBy,
    },
    /// The response does not fit the request (`400 invalid_dialog_response`).
    Rejected,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum AnnotationTarget {
    Instance,
    Tab { tab_id: TabId },
    Terminal { terminal_id: TerminalId },
    Frontend { frontend_id: FrontendId },
}

// A delta is a short-lived wire value; see `EngineFrame`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "delta", content = "value", rename_all = "snake_case")]
pub enum InstanceDelta {
    TabOpened(TabSnapshot),
    TabClosed {
        tab_id: TabId,
    },
    TabLabel {
        tab_id: TabId,
        label: TabLabelWire,
    },
    Phase {
        tab_id: TabId,
        phase: ExecutionPhase,
        current_workflow: Option<WorkflowSummary>,
        current_container: Option<AgentHandle>,
    },
    Workflow {
        tab_id: TabId,
        view: Option<WorkflowViewState>,
        invocation_id: Option<uuid::Uuid>,
        context_path: Option<PathBuf>,
        worktree_path: Option<PathBuf>,
    },
    SlotLaunched {
        tab_id: TabId,
        slot: SlotSnapshot,
    },
    SlotLaunchDescribed {
        tab_id: TabId,
        slot_id: SlotId,
        launch: crate::data::launch_metadata::LaunchMetadata,
    },
    SlotContainerName {
        tab_id: TabId,
        slot_id: SlotId,
        container_name: String,
    },
    SlotExited {
        tab_id: TabId,
        slot_id: SlotId,
        exit_code: Option<i32>,
        /// Final visible terminal grid, sent before the exit is applied so
        /// a slower terminal WebSocket cannot lose the last output frame.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "optional_base64_bytes"
        )]
        final_screen: Option<Vec<u8>>,
        /// The command retired this (sequential) window without replacing
        /// it: a viewer removes its backbone instead of waiting for the next
        /// launch to take the window over. Absent from older peers.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        retired: bool,
    },
    SlotStuck {
        tab_id: TabId,
        slot_id: SlotId,
        stuck: bool,
    },
    SlotStats {
        tab_id: TabId,
        slot_id: SlotId,
        stats: AgentStatsWire,
    },
    SlotCountdownKind {
        tab_id: TabId,
        slot_id: SlotId,
        kind: CountdownKind,
    },
    SlotYolo {
        tab_id: TabId,
        slot_id: SlotId,
        state: Option<YoloState>,
    },
    SlotAcpUpdate {
        tab_id: TabId,
        slot_id: SlotId,
        update: SessionUpdate,
    },
    SlotAcpPermission {
        tab_id: TabId,
        slot_id: SlotId,
        request: Option<PermissionRequest>,
    },
    GroupStarted {
        tab_id: TabId,
    },
    GroupFinished {
        tab_id: TabId,
    },
    FocusedSlot {
        tab_id: TabId,
        slot_id: Option<SlotId>,
    },
    Yolo {
        tab_id: TabId,
        state: Option<YoloState>,
    },
    YoloMode {
        tab_id: TabId,
        on: bool,
    },
    Stuck {
        tab_id: TabId,
        stuck: bool,
    },
    GitSummary {
        tab_id: TabId,
        summary: Option<GitDiffSummaryWire>,
    },
    StatusLine {
        tab_id: TabId,
        line: StatusLine,
    },
    StatusLogReset {
        tab_id: TabId,
    },
    AgentsDashboard {
        tab_id: TabId,
        data: Option<AgentsDashboardWire>,
    },
    LastContainerSummary {
        tab_id: TabId,
        summary: Option<LastContainerSummary>,
    },
    Annotations {
        target: AnnotationTarget,
        annotations: Annotations,
    },
    FrontendAttached(FrontendSummary),
    FrontendDetached {
        frontend_id: FrontendId,
        reason: String,
    },
    SquadHealth(SquadHealthWire),
    ActiveTabHint {
        tab_id: TabId,
    },
    DialogPending(PendingDialog),
    DialogResolved {
        dialog_id: DialogId,
    },
    /// Sent only to frontends that acknowledged the `projects` capability.
    Projects(ProjectsProjection),
    /// The tab's close grace countdown started, ticked or was cleared.
    TabClosing {
        tab_id: TabId,
        closing: Option<TabClosingWire>,
    },
    /// The Squad tab set changed; replaces the previous one wholesale.
    SquadTabSet(SquadTabSetWire),
}

impl InstanceDelta {
    /// The tab a delta is about, if any. The host uses it to keep
    /// named-project tabs away from frontends without project support.
    pub fn tab_id(&self) -> Option<&TabId> {
        match self {
            Self::TabOpened(tab) => Some(&tab.tab_id),
            Self::TabClosed { tab_id }
            | Self::TabLabel { tab_id, .. }
            | Self::Phase { tab_id, .. }
            | Self::Workflow { tab_id, .. }
            | Self::SlotLaunched { tab_id, .. }
            | Self::SlotLaunchDescribed { tab_id, .. }
            | Self::SlotContainerName { tab_id, .. }
            | Self::SlotExited { tab_id, .. }
            | Self::SlotStuck { tab_id, .. }
            | Self::SlotStats { tab_id, .. }
            | Self::SlotCountdownKind { tab_id, .. }
            | Self::SlotYolo { tab_id, .. }
            | Self::SlotAcpUpdate { tab_id, .. }
            | Self::SlotAcpPermission { tab_id, .. }
            | Self::GroupStarted { tab_id }
            | Self::GroupFinished { tab_id }
            | Self::FocusedSlot { tab_id, .. }
            | Self::Yolo { tab_id, .. }
            | Self::YoloMode { tab_id, .. }
            | Self::Stuck { tab_id, .. }
            | Self::GitSummary { tab_id, .. }
            | Self::StatusLine { tab_id, .. }
            | Self::StatusLogReset { tab_id }
            | Self::AgentsDashboard { tab_id, .. }
            | Self::LastContainerSummary { tab_id, .. }
            | Self::TabClosing { tab_id, .. }
            | Self::ActiveTabHint { tab_id } => Some(tab_id),
            Self::Annotations {
                target: AnnotationTarget::Tab { tab_id },
                ..
            } => Some(tab_id),
            Self::DialogPending(pending) => Some(&pending.tab_id),
            Self::Annotations { .. }
            | Self::FrontendAttached(_)
            | Self::FrontendDetached { .. }
            | Self::SquadHealth(_)
            | Self::DialogResolved { .. }
            | Self::SquadTabSet(_)
            | Self::Projects(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileChangeWire {
    pub path: String,
    pub change: GitFileChangeTypeWire,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitFileChangeTypeWire {
    Added,
    Modified,
    Deleted,
}

#[cfg(test)]
mod squad_wire_tests {
    use super::*;
    use crate::data::squad_tabs::{SquadRunTab, SquadTabSetWire};

    fn tab(closable: bool, refusal: Option<&str>) -> TabSnapshot {
        let cwd = PathBuf::from("/repo");
        TabSnapshot {
            open_request_id: None,
            tab_id: TabId::new(),
            session: SessionView {
                session_id: SessionId::new(),
                session_type: SessionType::Local {
                    workdir: cwd.clone(),
                },
                cwd: cwd.clone(),
                git_root: cwd,
                default_agent: None,
                labels: Default::default(),
            },
            kind: TabKindWire::Normal,
            label: TabLabelWire {
                text: "t".into(),
                color: LabelColorWire::Default,
            },
            execution_phase: ExecutionPhase::Idle,
            current_workflow: None,
            current_container: None,
            workflow: None,
            workflow_invocation_id: None,
            context_path: None,
            worktree_path: None,
            slots: vec![],
            focused_slot: None,
            yolo: None,
            yolo_mode: false,
            stuck: false,
            git_summary: None,
            status_log: vec![],
            agents_dashboard: None,
            last_container_summary: None,
            annotations: Annotations::new(),
            project_id: None,
            closable,
            submittable: true,
            close_refusal: refusal.map(str::to_owned),
            closing: None,
        }
    }

    #[test]
    fn dashboard_refuses_close_with_its_own_reason_and_normal_tabs_close() {
        assert_eq!(tab_close_rule(&tab(true, None)), Ok(()));
        let refused = tab_close_rule(&tab(false, Some("The Squad dashboard cannot be closed.")));
        assert_eq!(
            refused.unwrap_err().to_string(),
            "The Squad dashboard cannot be closed."
        );
        assert!(tab_close_rule(&tab(false, None))
            .unwrap_err()
            .to_string()
            .contains("cannot be closed"));
    }

    #[test]
    fn closable_tab_serializes_in_the_legacy_shape_and_legacy_parses_closable() {
        let json = serde_json::to_value(tab(true, None)).unwrap();
        for key in ["closable", "close_refusal", "closing"] {
            assert!(json.get(key).is_none(), "{key} must be omitted");
        }
        let parsed: TabSnapshot = serde_json::from_value(json).unwrap();
        assert!(parsed.closable && parsed.closing.is_none());
        let locked = tab(false, Some("no"));
        let back: TabSnapshot =
            serde_json::from_str(&serde_json::to_string(&locked).unwrap()).unwrap();
        assert_eq!(back, locked);
    }

    #[test]
    fn squad_entry_is_outside_entries_and_has_no_management_actions() {
        let projection = ProjectsProjection::default();
        assert_eq!(projection.entries.len(), 1);
        assert_eq!(projection.squad.status, SquadEntryStatus::Unknown);
        let targets = projection.strip_targets();
        assert_eq!(
            targets,
            vec![
                StripTarget::Default,
                StripTarget::NewProject,
                StripTarget::Squad
            ]
        );
        assert!(StripTarget::Default.in_ctrl_p_cycle());
        assert!(!StripTarget::Squad.in_ctrl_p_cycle());
        assert!(!StripTarget::NewProject.in_ctrl_p_cycle());
        assert!(!StripTarget::Squad.manageable());
        assert!(!StripTarget::Default.manageable());
    }

    #[test]
    fn projection_without_squad_parses_and_squad_round_trips() {
        let mut json = serde_json::to_value(ProjectsProjection::default()).unwrap();
        json.as_object_mut().unwrap().remove("squad");
        let parsed: ProjectsProjection = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.squad, SquadEntry::default());
        let with = ProjectsProjection {
            squad: SquadEntry {
                status: SquadEntryStatus::Disconnected {
                    reason: "gone".into(),
                },
                tabs: vec![TabId::new()],
                last_tab: None,
                attention: 2,
            },
            ..Default::default()
        };
        let back: ProjectsProjection =
            serde_json::from_str(&serde_json::to_string(&with).unwrap()).unwrap();
        assert_eq!(back, with);
    }

    #[test]
    fn new_deltas_round_trip_and_tab_closing_names_its_tab() {
        let tab_id = TabId::new();
        let closing = InstanceDelta::TabClosing {
            tab_id: tab_id.clone(),
            closing: Some(TabClosingWire {
                reason: RunEndWire::Declined,
                remaining_secs: 30,
                generation: 4,
            }),
        };
        assert_eq!(closing.tab_id(), Some(&tab_id));
        let set = InstanceDelta::SquadTabSet(SquadTabSetWire {
            revision: 1,
            dashboard_tab: TabId::new(),
            runs: vec![SquadRunTab {
                task_id: TaskId::new(),
                task_name: "n".into(),
                run_id: RunId::new(),
                tab_id: TabId::new(),
                session_id: SessionId::new(),
            }],
            dashboard_revision: 0,
        });
        assert_eq!(set.tab_id(), None);
        for delta in [closing, set] {
            let back: InstanceDelta =
                serde_json::from_str(&serde_json::to_string(&delta).unwrap()).unwrap();
            assert_eq!(back, delta);
        }
    }

    #[test]
    fn dashboard_kind_accepts_the_old_squad_spelling() {
        let kind: TabKindWire = serde_json::from_str("\"squad\"").unwrap();
        assert_eq!(kind, TabKindWire::Dashboard);
        assert_eq!(serde_json::to_string(&kind).unwrap(), "\"dashboard\"");
    }
}
