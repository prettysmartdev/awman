//! Workflow prerequisites (WI 0149), Layer 2: the flow that turns the
//! engine's prerequisite report, the resolved policy and a frontend into the
//! run's grants; the frontend trait it asks through; the `--prerequisite-*`
//! flags; the API/squad widening check; remembered grants are served by `/v1/grants`.
//!
//! The probes themselves are `engine::workflow::prerequisites`; the policy
//! merge is `data::config::workflows`; turning grants into mounts and env is
//! `OverlayEngine::prerequisite_grant_overlays`. Nothing here prompts
//! directly: every question goes through [`WorkflowPrerequisiteFrontend`].

mod plan;
pub(crate) use plan::WorkflowPreflightPlan;

mod flags;
mod flow;
mod frontend;
#[cfg(test)]
mod images;
mod scope;
mod selection;
pub use selection::{resolve_workflow_file, select_prerequisite};
mod task_policy;
mod widening;

pub use flags::{
    flags_applied_policy, parse_identity, parse_identity_only, parse_prerequisite_flags, parse_ssh,
    parse_token, policy_lines, policy_summary, prerequisite_flag_args, validate_identity,
    FLAG_CHECK, FLAG_IDENTITY, FLAG_SSH, FLAG_TOKEN, FLAG_UNRESOLVED,
};
pub use flow::{
    custom_agent_binaries, granted_fixed_identity, headless_for, policy_for, repo_overlay_notes,
    PreparedPrerequisites, PrerequisiteOutcome, WorkflowPrerequisiteFlow,
    WorkflowPrerequisiteFlowOptions, ACQUIRE_TRUST_NAME,
};
pub use frontend::{
    GapChoice, IdentityChoice, IdentityPersist, NamingReviewFrontend, PrerequisiteReportNext,
    SshChoice, TokenConsent, TokenSourceChoice, ToolChoice, WorkflowPrerequisiteFrontend,
};
pub use scope::{DirectoryIdentity, PrerequisiteScope};
pub use task_policy::{
    collect_task_prerequisites, edit_task_policy, task_policy_from_outcome, TaskPrerequisitePlan,
};
pub use widening::{
    apply_identity_ceiling, check_flag_widening, check_task_widening, remote_ceiling,
};
