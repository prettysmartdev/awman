//! Layer 2 contracts. Shared scenarios accept an explicit backend.

mod admission;
mod agent_permissions;
mod agent_version_policy;
mod automation_admission;
mod automation_observers;
mod aw_journeys;
pub(crate) mod aw_manifest;
mod builtin;
pub mod catalogue;
mod clean;
mod config;
mod credentials;
mod daemon;
mod differential;
mod draft_sync;
mod edit_artifacts;
mod failures;
mod host_settings_recovery;
mod launch_metadata;
mod misplaced_flags;
mod models;
mod native_plan;
mod prepare_only;
mod read_only_workspace;
mod relay;
mod retired_agents;
mod scaffolding;
mod scenarios;
mod secrets;
mod session_contention;
mod support;
mod wait_failures;
mod work_item_edit;
mod work_item_source;
mod workflow;
mod workflow_context;
mod worktree_naming;

mod native_resume;
pub(crate) mod settings_profiles;
mod skill_overlays;

mod credential_rotation;

pub(crate) mod project;

mod attach_metadata;
mod squad_editor;
