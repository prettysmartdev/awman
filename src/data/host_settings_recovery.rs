//! Frontend-facing recovery stages. Layer 2 supplies every choice and word.
use crate::data::{
    config::host_settings::{HostCopyAdjustment, HostCopySaveScope, PolicySource},
    host_settings_report::{BudgetDimension, HostSettingsBudgetExceeded, SizeInventory},
    message::UserMessage,
    prompt::{Prompt, TextPrompt},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub enum HostSettingsRecoveryPrompt {
    /// The sender lives only as long as the blocking measurement. Only
    /// the review travels over the wire, closed via the normal dialog feed.
    Measuring {
        review: crate::data::dialog::ReviewRequest,
        running: tokio::sync::watch::Receiver<()>,
    },
    Overview(Box<RecoveryOverview>),
    Sizes(SizesView),
    Limit(LimitQuestion),
    Exclusions(ExclusionsView),
    ExcludePath(TextPrompt, Option<RejectedInput>),
    SaveScope(Prompt<Option<HostCopySaveScope>>),
    SaveConfirm(Prompt<bool>),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostSettingsRecoveryAnswer {
    Unavailable,
    StopMeasuring,
    Overview(OverviewAction),
    Sizes(SizesAction),
    Limit(Option<String>),
    Exclusions(ExclusionsAction),
    ExcludePath(Option<String>),
    SaveScope(Option<HostCopySaveScope>),
    SaveConfirm(bool),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverviewAction {
    ShowSizes,
    ChangeLimits,
    ChooseExclusions,
    RetryOnce,
    SaveAndRetry,
    RetryUnchanged,
    Cancel,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOverview {
    pub prompt: Prompt<OverviewAction>,
    pub unavailable: Vec<(OverviewAction, String)>,
    pub failure: HostSettingsBudgetExceeded,
    pub roots: Vec<RootUsage>,
    pub pending: HostCopyAdjustment,
    pub notice: Option<UserMessage>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootUsage {
    pub root: String,
    #[serde(alias = "observed_bytes")]
    pub bytes: u64,
    #[serde(alias = "observed_entries")]
    pub entries: u64,
    #[serde(alias = "observations_complete")]
    pub complete: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizesView {
    pub title: String,
    pub heading: String,
    pub inventory: SizeInventory,
    pub proposed: Vec<usize>,
    /// Row indices for which Layer 2 offered Open.
    pub open_rows: Vec<usize>,
    pub can_go_up: bool,
    pub actions: Vec<(char, String, SizesActionKind)>,
    pub dismiss_label: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SizesActionKind {
    Open,
    ToggleExclude,
    Up,
    Done,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SizesAction {
    Open(usize),
    ToggleExclude(usize),
    Up,
    Done,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitQuestion {
    pub dimension: BudgetDimension,
    pub prompt: TextPrompt,
    pub rejected: Option<RejectedInput>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedInput {
    pub text: String,
    pub reason: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionsView {
    pub title: String,
    pub warning: String,
    pub entries: Vec<ExclusionEntry>,
    pub remaining: Option<RootUsage>,
    pub actions: Vec<(char, String, ExclusionsActionKind)>,
    pub dismiss_label: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionEntry {
    pub path: String,
    pub origin: PolicySource,
    pub proposed: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExclusionsActionKind {
    Add,
    Remove,
    Done,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExclusionsAction {
    Add,
    Remove(usize),
    Done,
}
