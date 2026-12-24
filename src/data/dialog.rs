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
    WorkflowControlBoard(WorkflowControlBoardState),
    WorkflowStepConfirm(WorkflowStepConfirmState),
    MountScope(MountScopeState),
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
    /// A keyed question. Built from a Layer 2 `Prompt<D>` by
    /// `InstanceCommandFrontend::pick_from_keyed_prompt`, which also decodes
    /// the answer, so every word and key here is the prompt's.
    Custom {
        title: String,
        body: String,
        keys: Vec<(char, String)>,
        /// What Esc (`Dismissed`) is called: the label of the prompt's
        /// `default_on_dismiss` choice, or `prompts::ABORT_LABEL` when
        /// dismissal aborts (`prompts::dismiss_label`).
        dismiss_label: String,
    },
    /// A keyed question whose body scrolls under a footer that is always on
    /// screen (the note, the keys and the Esc hint). Used for the trust
    /// reviews, where a `gated_keys` choice is accepted only once the body
    /// has been read in full, and for every question whose body can outgrow
    /// the terminal (workflow prerequisites, `config migrate`).
    Review(ReviewRequest),
    /// The unified branch/worktree name editor (WI 0172): every
    /// repository's branch and worktree leaf in one arrow-navigable,
    /// scrollable list. Answered `NamingEditor(action)`, `Dismissed`
    /// (= Done at the request's cursor) or `Interrupted` (Ctrl-C cancels the
    /// command). Esc while editing a field is handled by the frontend.
    NamingEditor(crate::data::naming_review::NamingEditorRequest),
    /// Host-settings budget recovery (WI 0165): one directory level of the
    /// selected settings, with Layer 2's row actions. Answered
    /// `HostSettingsSizes`; `Dismissed` means done.
    HostSettingsSizes(crate::data::host_settings_recovery::SizesView),
    /// Host-settings budget recovery: the whole resulting exclusion list.
    /// Answered `HostSettingsExclusions`; `Dismissed` means done.
    HostSettingsExclusions(crate::data::host_settings_recovery::ExclusionsView),
    SquadTaskEditor(Box<crate::data::squad_task_editor::TaskEditorView>),
}

/// A dialog response returned from the event loop to the command thread.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // The editor's whole draft is a typed dialog answer.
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
    /// The answer to a `MountScope` question: one of its prompt's values.
    MountScope(MountScopeDecision),
    /// The answer to a `NamingEditor` request.
    NamingEditor(crate::data::naming_review::NamingEditorAction),
    /// The answer to a `HostSettingsSizes` view: one of its typed actions.
    HostSettingsSizes(crate::data::host_settings_recovery::SizesAction),
    /// The answer to a `HostSettingsExclusions` view.
    HostSettingsExclusions(crate::data::host_settings_recovery::ExclusionsAction),
    SquadTaskEditor(crate::data::squad_task_editor::TaskEditorAction),
}

/// How much of the repository a launch below the Git root mounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountScopeDecision {
    MountGitRoot,
    MountCurrentDirOnly,
    Abort,
}

/// One answer to the Workflow Control Board or the step-complete question.
///
/// Layer 2 owns this table: which choices a board shows and offers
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

/// The available choice among `choices` whose key is `key`.
pub fn workflow_choice_for_key(
    choices: &[WorkflowChoiceOption],
    key: char,
) -> Option<WorkflowChoice> {
    choices
        .iter()
        .filter(|option| option.available)
        .map(|option| option.choice)
        .find(|choice| choice.key() == key)
}

/// One workflow choice as a board or the step-complete question shows it.
/// Layer 2 words the label and decides availability; a frontend adds only
/// its key, glyph or button.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowChoiceOption {
    pub choice: WorkflowChoice,
    pub label: String,
    /// False when the choice is shown but cannot be taken now; the engine
    /// refuses it.
    pub available: bool,
    /// Why an unavailable choice cannot be taken, when there is a reason to
    /// give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl WorkflowChoiceOption {
    /// `choice`, available.
    pub fn offered(choice: WorkflowChoice, label: impl Into<String>) -> Self {
        Self::when(choice, label, true, None)
    }

    /// `choice`, available only when `available`, with `reason` shown while
    /// it is not.
    pub fn when(
        choice: WorkflowChoice,
        label: impl Into<String>,
        available: bool,
        reason: Option<String>,
    ) -> Self {
        Self {
            choice,
            label: label.into(),
            available,
            unavailable_reason: if available { None } else { reason },
        }
    }
}

/// Whether `choices` lets `choice` be taken now.
pub fn offers_choice(choices: &[WorkflowChoiceOption], choice: WorkflowChoice) -> bool {
    choices.iter().any(|o| o.available && o.choice == choice)
}

/// The Workflow Control Board, as Layer 2 words it.
///
/// Layer 2 (`command::prompts::workflow_control_board`) builds the whole table: which
/// choices the board shows, their labels, which are available and why the
/// others are not, its title and what Esc is called. Frontends render it and
/// send the chosen [`WorkflowChoice`]; they keep only their keys, glyphs and
/// layout.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowControlBoardState {
    pub title: String,
    pub step_name: String,
    /// The board was opened by the focused step's failure (its container
    /// exited); `failure_lines` then describe that failure.
    pub failed: bool,
    /// The choices in display order: the four arrows (next in a new
    /// container, next in the same container, restart, back), finish, retry
    /// when a failed parallel peer can be relaunched, pause and abort. An
    /// unavailable choice is shown with its reason; the engine refuses it.
    pub choices: Vec<WorkflowChoiceOption>,
    /// Whether Esc hides the board while keeping the workflow active,
    /// including final review after containers exit. Copied from
    /// `AvailableActions::can_dismiss`. Otherwise Esc pauses; Pause stays an
    /// explicit choice either way.
    pub can_dismiss: bool,
    /// What Esc (`Dismissed`) is called on this board.
    pub dismiss_label: String,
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
    /// True when the board was opened while a parallel group is running. The
    /// arrows then act on the whole group, and their labels say so.
    pub in_parallel_group: bool,
}

impl WorkflowControlBoardState {
    /// The option for `choice`, when the board shows it.
    pub fn option(&self, choice: WorkflowChoice) -> Option<&WorkflowChoiceOption> {
        self.choices.iter().find(|o| o.choice == choice)
    }

    /// Whether the board lets `choice` be taken now.
    pub fn offers(&self, choice: WorkflowChoice) -> bool {
        offers_choice(&self.choices, choice)
    }
}

/// The lighter question asked when a step completes and the next one is
/// known. `command::prompts::workflow_step_confirm` words it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowStepConfirmState {
    pub completed_step: String,
    pub next_step: String,
    pub title: String,
    pub question: String,
    /// Advance, or open the full control board.
    pub choices: Vec<WorkflowChoiceOption>,
    /// What Esc (`Dismissed`) is called: it pauses the workflow.
    pub dismiss_label: String,
}

/// Built by `command::prompts::workflow_step_confirm`, which owns its words.
impl WorkflowStepConfirmState {
    /// The option for `choice`, when the question shows it.
    pub fn option(&self, choice: WorkflowChoice) -> Option<&WorkflowChoiceOption> {
        self.choices.iter().find(|o| o.choice == choice)
    }
}

/// The question asked when the working directory is below the Git root.
/// `prompt` (`command::prompts::mount_scope`) holds its wording, its choices
/// and what a dismissal answers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MountScopeState {
    pub git_root: String,
    pub cwd: String,
    pub prompt: Prompt<MountScopeDecision>,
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
            Self::WorkflowControlBoard(_) => "workflow_control_board",
            Self::WorkflowStepConfirm(_) => "workflow_step_confirm",
            Self::MountScope(_) => "mount_scope",
            Self::ConfigShow { .. } => "config_show",
            Self::Custom { .. } => "custom",
            Self::Review(_) => "review",
            Self::NamingEditor(_) => "naming_editor",
            Self::HostSettingsSizes(_) => "host_settings_sizes",
            Self::HostSettingsExclusions(_) => "host_settings_exclusions",
            Self::SquadTaskEditor(_) => "squad_task_editor",
        }
    }
    /// A presenter can close these once their underlying report is stale.
    pub fn auto_closes(&self) -> bool {
        matches!(
            self,
            Self::WorkflowControlBoard(_) | Self::WorkflowStepConfirm(_)
        ) || matches!(self, Self::Review(review) if review.auto_close)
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
            Self::SquadTaskEditor(_) => {
                matches!(response, R::SquadTaskEditor(_) | R::Cancel | R::Dismissed)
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
                matches!(response, R::Workflow(choice) if board.offers(*choice))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::WorkflowStepConfirm(confirm) => {
                matches!(response, R::Workflow(choice) if offers_choice(&confirm.choices, *choice))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::MountScope(state) => {
                matches!(response, R::MountScope(d) if state.prompt.choices.iter().any(|c| c.value == *d))
                    || matches!(response, R::Cancel | R::Dismissed)
            }
            Self::NamingEditor(editor) => {
                matches!(response, R::NamingEditor(action) if editor.accepts(action))
                    || matches!(response, R::Dismissed)
            }
            Self::HostSettingsSizes(view) => {
                use crate::data::host_settings_recovery::SizesAction as A;
                let rows = view.inventory.rows.len();
                matches!(response, R::HostSettingsSizes(A::Open(i)) if view.open_rows.contains(i))
                    || matches!(response, R::HostSettingsSizes(A::ToggleExclude(i)) if *i < rows)
                    || matches!(response, R::HostSettingsSizes(A::Up) if view.can_go_up)
                    || matches!(
                        response,
                        R::HostSettingsSizes(A::Done) | R::Cancel | R::Dismissed
                    )
            }
            Self::HostSettingsExclusions(view) => {
                use crate::data::host_settings_recovery::ExclusionsAction as A;
                matches!(response, R::HostSettingsExclusions(A::Remove(i)) if *i < view.entries.len())
                    || matches!(
                        response,
                        R::HostSettingsExclusions(A::Add | A::Done) | R::Cancel | R::Dismissed
                    )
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
    /// Progress that the command closes when the reported work finishes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_close: bool,
    /// What Esc (`Dismissed`) is called; always named by Layer 2
    /// (`prompts::dismiss_label`).
    pub dismiss_label: String,
}
impl ReviewRequest {
    pub fn new(
        title: String,
        body: String,
        keys: Vec<(char, String)>,
        gated_keys: Vec<char>,
        dismiss_label: String,
    ) -> Self {
        Self {
            title,
            body: ReviewBody::Exact(body),
            note: String::new(),
            keys,
            gated_keys,
            candidates: false,
            auto_close: false,
            dismiss_label,
        }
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

impl DialogResponse {
    /// The wire `kind` of this answer.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Yes => "yes",
            Self::No => "no",
            Self::Cancel => "cancel",
            Self::Text(_) => "text",
            Self::Secret(_) => "secret",
            Self::Index(_) => "index",
            Self::Char(_) => "char",
            Self::Dismissed => "dismissed",
            Self::ConfigEdit(_) => "config_edit",
            Self::Workflow(_) => "workflow",
            Self::MountScope(_) => "mount_scope",
            Self::NamingEditor(_) => "naming_editor",
            Self::HostSettingsSizes(_) => "host_settings_sizes",
            Self::HostSettingsExclusions(_) => "host_settings_exclusions",
            Self::SquadTaskEditor(_) => "squad_task_editor",
        }
    }
}

#[cfg(test)]
mod fixture_tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Every request kind. A new variant fails to compile in `kind_name` and
    /// in `listed` below until it is named here, and then fails the test
    /// until it has a fixture.
    const REQUEST_KINDS: &[&str] = &[
        "yes_no",
        "text_input",
        "secret_input",
        "terminal_release",
        "terminal_restore",
        "multiline_input",
        "list_picker",
        "workflow_control_board",
        "workflow_step_confirm",
        "mount_scope",
        "config_show",
        "custom",
        "review",
        "naming_editor",
        "host_settings_sizes",
        "host_settings_exclusions",
        "squad_task_editor",
    ];

    /// Every answer kind; see [`REQUEST_KINDS`].
    const RESPONSE_KINDS: &[&str] = &[
        "interrupted",
        "yes",
        "no",
        "cancel",
        "text",
        "secret",
        "index",
        "char",
        "dismissed",
        "config_edit",
        "workflow",
        "mount_scope",
        "naming_editor",
        "host_settings_sizes",
        "host_settings_exclusions",
        "squad_task_editor",
    ];

    /// A new variant breaks this match until it is added to the lists.
    #[allow(dead_code)]
    fn listed(request: &DialogRequest, response: &DialogResponse) {
        match request {
            DialogRequest::YesNo { .. }
            | DialogRequest::TextInput { .. }
            | DialogRequest::SecretInput { .. }
            | DialogRequest::TerminalRelease { .. }
            | DialogRequest::TerminalRestore
            | DialogRequest::MultilineInput { .. }
            | DialogRequest::ListPicker { .. }
            | DialogRequest::WorkflowControlBoard(_)
            | DialogRequest::WorkflowStepConfirm(_)
            | DialogRequest::MountScope(_)
            | DialogRequest::ConfigShow { .. }
            | DialogRequest::Custom { .. }
            | DialogRequest::Review(_)
            | DialogRequest::NamingEditor(_)
            | DialogRequest::HostSettingsSizes(_)
            | DialogRequest::HostSettingsExclusions(_)
            | DialogRequest::SquadTaskEditor(_) => {}
        }
        match response {
            DialogResponse::Interrupted
            | DialogResponse::Yes
            | DialogResponse::No
            | DialogResponse::Cancel
            | DialogResponse::Text(_)
            | DialogResponse::Secret(_)
            | DialogResponse::Index(_)
            | DialogResponse::Char(_)
            | DialogResponse::Dismissed
            | DialogResponse::ConfigEdit(_)
            | DialogResponse::Workflow(_)
            | DialogResponse::MountScope(_)
            | DialogResponse::NamingEditor(_)
            | DialogResponse::HostSettingsSizes(_)
            | DialogResponse::HostSettingsExclusions(_)
            | DialogResponse::SquadTaskEditor(_) => {}
        }
    }

    fn fixtures(text: &str) -> Vec<serde_json::Value> {
        serde_json::from_str(text).unwrap()
    }

    /// The dialog fixtures are the wire Rust speaks: every request and
    /// answer decodes and encodes back to the same JSON, and together they
    /// cover every kind there is.
    #[test]
    fn the_dialog_fixtures_round_trip_every_kind() {
        let mut seen = BTreeSet::new();
        for value in fixtures(include_str!("../../tests/fixtures/dialog-requests.json")) {
            let request: DialogRequest =
                serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("{e}: {value}"));
            assert_eq!(serde_json::to_value(&request).unwrap(), value);
            assert_eq!(value["kind"], request.kind_name());
            seen.insert(request.kind_name());
        }
        assert_eq!(seen, REQUEST_KINDS.iter().copied().collect::<BTreeSet<_>>());

        let mut seen = BTreeSet::new();
        for value in fixtures(include_str!("../../tests/fixtures/dialog-responses.json")) {
            let response: DialogResponse =
                serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("{e}: {value}"));
            assert_eq!(serde_json::to_value(&response).unwrap(), value);
            assert_eq!(value["kind"], response.kind_name());
            seen.insert(response.kind_name());
        }
        assert_eq!(
            seen,
            RESPONSE_KINDS.iter().copied().collect::<BTreeSet<_>>()
        );
    }
}
