//! Layer 2: command + dispatch.
//!
//! Built on top of Layer 0 (`src/data/`) and Layer 1 (`src/engine/`). Owns
//! the canonical command catalogue, the typed dispatch system, and one
//! `*Command` struct per awman command. No upward calls into Layer 3
//! (frontends) or Layer 4 (the binary entrypoints).

pub mod automation;
pub mod commands;
pub mod context;
pub mod daemon_api;
pub mod dispatch;
pub mod error;
pub mod git_summary;
pub mod headless;
pub mod host_output;
pub mod interaction;
pub mod launch;
pub mod program_status_projection;
pub mod prompts;
pub mod session_create;
pub mod session_git_transport;
pub mod session_leases;
pub mod session_lifecycle;
pub mod session_setup;
pub mod startup;
pub mod stats_sampler;
pub mod terminals;
pub mod work_item;

pub use dispatch::catalogue::{CommandCatalogue, CommandSpec, FlagSpec, FrontendVisibility};
pub use dispatch::{
    BuiltCommand, CommandFrontend, CommandOutcome, Dispatch, DispatchFrontend, Engines,
    ParsedCommandBoxInput,
};
pub use error::CommandError;
pub use session_create::{
    SessionCreatePlan, SessionCreatePolicy, SessionCreateRequest, DEFAULT_REPO_URL_SCHEMES,
};
pub use session_setup::{SessionSetup, SessionSetupPresenter};
pub use startup::{Startup, StartupOutcome};

pub mod daemon_runtime;

// WI 0142 — instances, the builtin/daemon backends, the integration registry and the
// builtin-vs-daemon hand-off. Scaffolded by architecture-design-contract; see
// /awman/context/workflow/0142-design.md §3–§4 for each module's contract.
pub mod engine_handoff;
pub mod instance;
pub mod integrations;

pub mod git_credential_helper;

pub mod worker;

pub mod project;

pub mod recovery;
