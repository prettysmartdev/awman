//! Per-command frontend trait impls for the CLI.
//!
//! Most per-command frontend traits in `src/command/commands/` are pure
//! marker traits (e.g. `ConfigCommandFrontend`, `RemoteCommandFrontend`)
//! whose only requirement is `UserMessageSink + Send + Sync`. Those are
//! satisfied by the umbrella impls in `command_frontend.rs`.
//!
//! The per-command modules in this directory carry the impls for the
//! richer traits — `Init`, `Ready`, `Chat`, `ExecPrompt`,
//! `ExecWorkflow`, `Api` — which require additional Q&A,
//! reporting, or container-frontend hooks.

pub(crate) mod agents;
mod attach;
pub(crate) mod helpers;
pub(crate) mod queue;
pub(crate) mod render;

pub(crate) mod squad;

mod chat;
mod clean;
mod daemon;
mod exec_prompt;
mod exec_workflow;
mod init;
// WI 0118: project management rendering.
mod project;
pub(crate) mod ready;
pub(crate) mod ready_source_prompt;
pub(crate) mod relay;

// Engine-level frontend trait impls used by multiple commands.
mod acp_frontend;
mod agent_auth;
mod agent_setup;
mod agent_trust;
mod container_frontend_marker;
mod mount_scope;
mod workflow_frontend_marker;
pub(crate) mod workflow_prerequisites;
mod worktree_lifecycle_marker;

pub mod link;
