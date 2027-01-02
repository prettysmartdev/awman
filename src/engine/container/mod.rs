//! `engine::container` — `ContainerRuntime`, the container-class
//! `AgentRuntimeEngine` impl, and the typed `ContainerOption` enum.
//!
//! The Docker and Apple backends are `pub(super)` and their concrete types
//! are invisible to callers outside this module. All callers go through
//! `ContainerRuntime::build`.
//!
//! This module re-exports only container-paradigm-specific items.
//! Cross-paradigm types (`AgentInstance`, `AgentExecution`, `AgentFrontend`,
//! `AgentHandle`, …) live in `src/engine/agent_runtime/`.

mod agent_argv;
#[cfg(test)]
pub(crate) use agent_argv::AgentArgv;
pub mod agent_version;
pub(crate) mod apple;
pub(crate) mod attach_protocol;
mod attach_socket;
pub(crate) mod backend;
pub mod background;
pub(crate) mod builtin;
#[cfg(any(windows, test))]
mod conpty_startup;
mod deferred;
pub mod display;
pub(crate) mod docker;
mod docker_host_access;
pub(crate) mod docker_network;
mod exclusion_mounts;
pub use docker::validate_attach_git_protection;
pub(crate) mod host_cli_backend;
pub mod host_env_denylist;
pub(crate) mod image_metadata;
pub mod instance;
pub mod io_bridge;
pub mod naming;
pub mod options;
pub mod phase_step;
pub mod phase_tools;
mod process;
pub mod runtime;

pub mod timing;

pub use background::BackgroundContainer;

pub use instance::ContainerId;
pub use naming::generate_container_name;
pub use options::{
    AgentSettings, AutoMode, ContainerName, ContainerOption, CpuLimit, Entrypoint, EnvLiteral,
    EnvVar, ImageRef, MemoryLimit, ModelFlagForm, OverlayPermission, OverlaySpec, PlanMode,
    YoloMode,
};
pub use phase_step::PhaseStepContainerSpec;
pub use runtime::ContainerRuntime;

/// The root user's home: where an agent runs when its image declares no
/// other home, and the one fallback wherever no image home is known.
pub const DEFAULT_CONTAINER_HOME: &str = "/root";

/// Cancellation and deadline for one host build step. Part of the
/// `image_prep::builder::LocalImageBuilder` seam, so it is public; it carries
/// no way to run anything.
pub use host_cli_backend::BuildControl;

/// The host build helpers `image_prep::builder::HostLocalImageBuilder` drives
/// (WI 0125's source-matched builder). `host_cli_backend` itself stays private
/// to the CLI backends: this facade exposes only probe/inspect/build plumbing,
/// so agent execution is unreachable from the build handle.
pub(crate) mod host_build {
    pub(crate) use super::host_cli_backend::{
        tail, BuildArgv, HostCommandRunner, ProcessHostCommandRunner, PROBE_TIMEOUT,
    };
    pub(crate) use super::image_metadata::parse_inspection as parse_image_inspection;
}

mod build_request;
pub use build_request::{BuildRequest, BuildTarget};
