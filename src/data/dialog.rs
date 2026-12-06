//! Serializable dialog requests and answers; rendering state lives in the frontend.
use crate::data::config::show::{ConfigEditRequest, ConfigShowRejectedEdit, ConfigShowRow};
pub use crate::data::ids::DialogId;
use crate::data::prompt::Prompt;

/// A dialog request sent from the command thread to the event loop.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DialogRequest {
    YesNo {
        title: String,
        body: String,
    },
    TextInput {
        title: String,
        prompt: String,
        default_text: Option<String>,
    },
    /// A masked prompt for a secret (WI 0149). Typed characters render as
    /// `•`; the value is never echoed, logged or kept after the answer.
    SecretInput {
        title: String,
        prompt: String,
    },
    /// Leave the alternate screen and raw mode so a host command can use the
    /// terminal. Answered `Yes` once the terminal is released.
    TerminalRelease {
        title: String,
        terminal_id: Option<crate::data::ids::TerminalId>,
    },
    /// Re-enter the alternate screen after a `TerminalRelease`. Answered
    /// `Dismissed` once the screen is back.
    TerminalRestore,
    MultilineInput {
        title: String,
        prompt: String,
        /// Text the editor opens holding (WI 0110). `None` opens empty. Used
        /// by edit interviews, where an untouched box must mean "keep what
        /// is there" rather than "erase it".
        default_text: Option<String>,
    },
    ListPicker {
        title: String,
        items: Vec<String>,
    },
    KindSelect {
        title: String,
        options: Vec<(String, String)>,
    },
    WorkflowControlBoard(WorkflowControlBoardState),
    WorkflowStepConfirm(WorkflowStepConfirmState),
    MountScope(MountScopeState),
    AgentAuth(AgentAuthState),
    ConfigShow {
        rows: Vec<ConfigShowRow>,
        /// Initially selected row, so the dialog can reopen on the field the
        /// user just edited instead of jumping back to the top.
        selected: usize,
        /// The previous edit, when it was rejected (invalid value or failed
        /// write). The dialog reopens in edit mode with the input preserved
        /// and the reason displayed.
        rejected: Option<ConfigShowRejectedEdit>,
    },
    Custom {
        title: String,
        body: String,
        keys: Vec<(char, String)>,
    },
    /// A keyed question whose body scrolls under a footer that is always on
    /// screen (the note, the keys and the Esc hint). Used for the trust
    /// reviews, where a `gated_keys` choice is accepted only once the body
    /// has been read in full, and for every question whose body can outgrow
    /// the terminal (workflow prerequisites, `config migrate`).
    Review(ReviewRequest),
}

/// A dialog response returned from the event loop to the command thread.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum DialogResponse {
    Interrupted,
    Yes,
    No,
    Cancel,
    Text(String),
    /// The answer to a `SecretInput`. Wrapped in a `SecretString` before it
    /// leaves the dialog; its `Debug` is redacted.
    #[serde(with = "crate::data::secret::frontend_wire")]
    Secret(crate::data::secret::SecretString),
    Index(usize),
    Char(char),
    Dismissed,
    /// A config-table edit, as the command layer's own type.
    ///
    /// Before WI 0114 F-20 this rode `Text` as a tab-separated
    /// `"field\tvalue\tscope"` string that `dialog_router.rs` formatted and
    /// `per_command/config.rs` split back apart — a private wire protocol
    /// between two files, with a silent `Ok(None)` whenever the split did not
    /// yield three parts.
    ConfigEdit(ConfigEditRequest),
    /// The answer to a `WorkflowControlBoard` or `WorkflowStepConfirm`, as
    /// the engine's own choice rather than a key a frontend picked.
    Workflow(WorkflowChoice),
}

/// One answer to the Workflow Control Board or the step-complete question.
///
/// Layer 2 owns this table: which choices a board offers
/// ([`WorkflowControlBoardState::choices`]), what each is called, and the key
/// a keyed frontend types for it ([`WorkflowChoice::key`]). Frontends send
/// the choice itself, so no frontend can invent a key the engine misreads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowChoice {
    /// Run the next step in a new container (`→`).
    LaunchNext,
    /// Run the next step in the current container (`↓`).
    ContinueCurrent,
    /// Run the current step again (`↑`).
    RestartCurrent,
    /// Cancel back to the previous step (`←`).
    CancelToPrevious,
    FinishWorkflow,
    /// Relaunch the failed parallel peer the board names.
    RetryFailedStep,
    Pause,
    Abort,
    /// From the step-complete question: open the full control board instead.
    OpenControlBoard,
}

impl WorkflowChoice {
    /// The key a keyed frontend (the CLI, the TUI's character keys) types
    /// for this choice.
    pub fn key(self) -> char {
        match self {
            Self::LaunchNext => '>',
            Self::ContinueCurrent => 'v',
            Self::RestartCurrent => '^',
            Self::CancelToPrevious => '<',
            Self::FinishWorkflow => 'f',
            Self::RetryFailedStep => 'r',
            Self::Pause => 'p',
            Self::Abort => 'a',
            Self::OpenControlBoard => 'W',
        }
    }
}

/// The choice among `choices` whose key is `key`.
pub fn workflow_choice_for_key(
    choices: &[(WorkflowChoice, String)],
    key: char,
) -> Option<WorkflowChoice> {
    choices
        .iter()
        .map(|(choice, _)| *choice)
        .find(|choice| choice.key() == key)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowControlBoardState {
    pub step_name: String,
    pub can_launch_next: bool,
    pub can_continue_current: bool,
    pub can_restart: bool,
    pub can_go_back: bool,
    pub can_finish: bool,
    /// Human-readable reason explaining why "continue in current container"
    /// is not available (e.g. "next step uses a different agent"). Rendered
    /// in DarkGray underneath the disabled `[↓]` line so users understand
    /// why it's greyed out.
    pub continue_unavailable_reason: Option<String>,
    pub cancel_to_previous_unavailable_reason: Option<String>,
    pub finish_workflow_unavailable_reason: Option<String>,
    /// Reason "Restart current step" is unavailable — set in a parallel group
    /// where restart applies only to the focused container (WI-0096 §10).
    /// Rendered in DarkGray under the dimmed Restart line.
    pub restart_unavailable_reason: Option<String>,
    /// Whether Esc hides the board while keeping the workflow active,
    /// including final review after containers exit. Copied from
    /// `AvailableActions::can_dismiss`; [p] remains an explicit pause.
    pub can_dismiss: bool,
    /// Custom label for the right-arrow (launch-next) action, copied from
    /// `AvailableActions.launch_next_label`. `None` renders the default
    /// "Next: new container". The dynamic leader step sets this to
    /// "Start dynamic workflow".
    pub launch_next_label: Option<String>,
    /// The step this Workflow Control Board's actions apply to (WI-0096 §10).
    /// In a parallel group this is the currently-focused container. Defaults to
    /// `step_name` for single-step workflows.
    pub focused_step_name: String,
    /// Number of steps in the focused step's parallel group. `0` means the
    /// focused step is not part of a multi-step parallel batch.
    pub parallel_peer_count: usize,
    /// Live peers still running in the focused step's parallel group (excludes
    /// the focused step). A final yolo review can finish with peers still live.
    pub parallel_peers_running: usize,
    /// Detail lines for the failure that opened this board (exit code, signal,
    /// run duration), copied from `AvailableActions::step_failure`. Empty on an
    /// ordinary between-steps board (WI-0115 §1).
    pub failure_lines: Vec<String>,
    /// The focused agent's current report, shown as status information even
    /// when the step is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_line: Option<String>,
    /// A peer in the still-running parallel group that already failed and
    /// can be relaunched now with `[r]`, copied from
    /// `AvailableActions::retry_failed_step`. Rendered as a red line below the
    /// arrow options.
    pub retry_failed_step: Option<String>,
    /// True when the board was opened while a parallel group is running. The
    /// arrows then act on the whole group, and their labels say so.
    pub in_parallel_group: bool,
}

impl WorkflowControlBoardState {
    /// The choices this board offers, in display order, each with its label.
    /// Esc (`Dismissed`) is always available besides these: it dismisses a
    /// running step's board and pauses otherwise.
    pub fn choices(&self) -> Vec<(WorkflowChoice, String)> {
        let group = self.in_parallel_group;
        let mut choices = Vec::new();
        if self.can_launch_next {
            let label = self.launch_next_label.clone().unwrap_or_else(|| {
                if group {
                    "Next (cancel group)".into()
                } else {
                    "Next: new container".into()
                }
            });
            choices.push((WorkflowChoice::LaunchNext, label));
        }
        if self.can_continue_current {
            choices.push((
                WorkflowChoice::ContinueCurrent,
                "Next: same container".into(),
            ));
        }
        if self.can_restart && self.restart_unavailable_reason.is_none() {
            let label = if group {
                "Restart group / agent"
            } else {
                "Restart current step"
            };
            choices.push((WorkflowChoice::RestartCurrent, label.into()));
        }
        if self.can_go_back {
            let label = if group {
                "Back (cancel group)"
            } else {
                "Cancel to previous step"
            };
            choices.push((WorkflowChoice::CancelToPrevious, label.into()));
        }
        if self.can_finish {
            choices.push((WorkflowChoice::FinishWorkflow, "Finish workflow".into()));
        }
        if let Some(step) = &self.retry_failed_step {
            choices.push((
                WorkflowChoice::RetryFailedStep,
                format!("Retry failed step '{step}'"),
            ));
        }
        choices.push((WorkflowChoice::Pause, "Pause".into()));
        choices.push((WorkflowChoice::Abort, "Abort".into()));
        choices
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowStepConfirmState {
    pub completed_step: String,
    pub next_step: String,
}

impl WorkflowStepConfirmState {
    /// The choices the step-complete question offers besides Esc (pause).
    pub fn choices(&self) -> Vec<(WorkflowChoice, String)> {
        vec![
            (
                WorkflowChoice::LaunchNext,
                format!("Advance to '{}'", self.next_step),
            ),
            (
                WorkflowChoice::OpenControlBoard,
                "Workflow control board".into(),
            ),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MountScopeState {
    pub git_root: String,
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentAuthState {
    pub agent_name: String,
    pub env_vars: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ReviewBody {
    /// Every character kept, hard-wrapped at the edge: a reviewed argv must
    /// read exactly as it will run.
    Exact(String),
    /// Word-wrapped text; each line keeps its own indentation, so indented
    /// JSON in a preview still lines up.
    Prose(String),
    /// The workflow prerequisite report, one entry per check.
    Prerequisites(crate::data::workflow_prerequisites::WorkflowPrerequisiteReport),
}

impl DialogRequest {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::YesNo { .. } => "yes_no",
            Self::TextInput { .. } => "text_input",
            Self::SecretInput { .. } => "secret_input",
            Self::TerminalRelease { .. } => "terminal_release",
            Self::TerminalRestore => "terminal_restore",
            Self::MultilineInput { .. } => "multiline_input",
            Self::ListPicker { .. } => "list_picker",
            Self::KindSelect { .. } => "kind_select",
            Self::WorkflowControlBoard(_) => "workflow_control_board",
            Self::WorkflowStepConfirm(_) => "workflow_step_confirm",
            Self::MountScope(_) => "mount_scope",
            Self::AgentAuth(_) => "agent_auth",
            Self::ConfigShow { .. } => "config_show",
            Self::Custom { .. } => "custom",
            Self::Review(_) => "review",
        }
    }
    /// Validates the answer shape and the set of choices offered by this request.
    pub fn accepts(&self, response: &DialogResponse) -> bool {
        use DialogResponse as R;
        if matches!(response, R::Interrupted) {
            return true;
        }
        match self {
            Self::YesNo { .. } => {
                matches!(response, R::Yes | R::No | R::Cancel | R::Dismissed)
            }
            Self::TextInput { .. } | Self::MultilineInput { .. } => {
                matches!(response, R::Text(_) | R::Cancel | R::Dismissed)
            }
            Self::SecretInput { .. } => matches!(response, R::Secret(_) | R::Cancel | R::Dismissed),
            Self::TerminalRelease { .. } => matches!(response, R::Yes),
            Self::TerminalRestore => matches!(response, R::Dismissed),
            Self::ListPicker { items, .. } => {
                matches!(response,R::Index(index) if *index < items.len())
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::KindSelect { options, .. } => {
                matches!(response,R::Index(index) if *index < options.len())
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::ConfigShow { .. } => {
                matches!(response, R::ConfigEdit(_) | R::Cancel | R::Dismissed)
            }
            Self::Custom { keys, .. } => {
                matches!(response,R::Char(key) if keys.iter().any(|(k,_)| k == key))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::Review(review) => {
                matches!(response,R::Char(key) if review.keys.iter().any(|(k,_)| k == key))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::WorkflowControlBoard(board) => {
                matches!(response, R::Workflow(choice) if board.choices().iter().any(|(c, _)| c == choice))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::WorkflowStepConfirm(confirm) => {
                matches!(response, R::Workflow(choice) if confirm.choices().iter().any(|(c, _)| c == choice))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::MountScope(_) | Self::AgentAuth(_) => {
                matches!(response, R::Char(_) | R::Cancel | R::Dismissed)
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewRequest {
    pub title: String,
    pub body: ReviewBody,
    pub note: String,
    pub keys: Vec<(char, String)>,
    pub gated_keys: Vec<char>,
    /// The digit keys pick one of several long candidates. A frontend that
    /// pins short key hints below the body may list their labels with the
    /// body instead.
    #[serde(default)]
    pub candidates: bool,
    pub dismiss_label: Option<String>,
}
impl ReviewRequest {
    pub fn new(
        title: String,
        body: String,
        keys: Vec<(char, String)>,
        gated_keys: Vec<char>,
    ) -> Self {
        Self {
            title,
            body: ReviewBody::Exact(body),
            note: String::new(),
            keys,
            gated_keys,
            candidates: false,
            dismiss_label: None,
        }
    }

    /// A question with no gated key: `body` scrolls, Esc answers
    /// `default_on_dismiss` and is labelled with that choice.
    pub fn question<D: PartialEq>(prompt: &Prompt<D>, body: ReviewBody) -> Self {
        let dismiss_label = prompt.default_on_dismiss.as_ref().and_then(|default| {
            prompt
                .choices
                .iter()
                .find(|choice| &choice.value == default)
                .map(|choice| choice.label.clone())
        });
        Self {
            dismiss_label,
            ..Self::new(
                prompt.title.clone(),
                String::new(),
                prompt
                    .choices
                    .iter()
                    .map(|choice| (choice.key, choice.label.clone()))
                    .collect(),
                Vec::new(),
            )
        }
        .with_body(body)
    }

    pub fn with_body(mut self, body: ReviewBody) -> Self {
        self.body = body;
        self
    }

    pub fn with_note(mut self, note: String) -> Self {
        self.note = note;
        self
    }
}
