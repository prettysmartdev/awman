//! Layer 0: data
//!
//! This layer owns every data definition, config concern, filesystem access,
//! and database concern. No business logic, no container interaction, no git
//! operations, no workflow execution, no command logic, and no frontend code
//! is permitted at this layer. See `aspec/architecture/2026-grand-architecture.md`.

pub mod agent_output_format;
pub mod api_lifecycle_store;
pub mod builtin_runtime;
#[cfg(unix)]
pub mod builtin_state;
pub mod ci_poll_event;
pub mod clock;
// `command_status::CommandStatus` (API command rows) is not re-exported here;
// `data::InvocationStatus` names the in-memory session command status.
pub mod checkout_allocation;
pub mod checkout_paths;
pub mod cleanup;
pub mod command_cleanups;
pub mod command_status;
pub mod config;
pub mod context;
pub mod dynamic_workflow_assets;
pub mod error;
pub mod execution_event;
pub mod fs;
pub mod git_layout;
pub mod ids;
pub mod image_build_lock;
pub mod image_build_state;
pub mod image_inputs;
pub mod image_tags;
pub mod init_files;
pub mod issue;
pub mod jsonc;
pub mod merge_fix_prompt;
pub mod message;
pub mod mount_authority;
pub mod naming_review;
pub mod network;
pub mod oci_cache;
pub mod oci_identity;
pub mod oci_source_key;
pub mod program_status;
pub mod prompt;
pub mod push_recovery;
pub mod ready_image;
pub mod ready_phase;
pub mod ready_summary;
pub mod repo_dockerfile_paths;
pub mod session;
pub mod session_manager;
pub mod session_setup_event;
pub mod session_snapshots;
pub mod session_status;
pub mod setup_step;
pub mod squad_tabs;
pub mod step_status;
pub mod storage_full;
pub mod templates;
pub mod terminal;
pub mod text;
pub mod wire;
pub mod work_item;
pub mod work_item_ref;
pub mod worker;
pub mod workflow_cleanup;
pub mod workflow_dag;
pub mod workflow_definition;
pub mod workflow_prompt_template;
pub mod workflow_state;
pub mod workflow_state_store;
pub mod workspace_snapshot;

pub use api_lifecycle_store::{CommandLifecycleStore, RunRecord};
pub use error::DataError;
pub use fs::api_db::{CommandResult, WorkerId};
pub use image_tags::{agent_image_tag, project_image_tag, repo_hash};
pub use repo_dockerfile_paths::RepoDockerfilePaths;
pub use session::{
    AgentHandle, AgentName, CommandInvocation, GitRootResolver, InvocationStatus, Session,
    SessionId, SessionLogEntry, SessionLogKind, SessionState, SessionType,
};
pub use session_manager::{InMemorySessionStore, SessionManager, SessionStore};
pub use workflow_dag::{detect_cycle, validate_references, WorkflowDag};
pub use workflow_definition::{detect_format, Workflow, WorkflowFormat, WorkflowStep};
pub use workflow_state::{
    PhaseStepState, PhaseStepStatus, StepState, WorkflowState, WorkflowStepInfo, WorkflowSummary,
    WORKFLOW_STATE_SCHEMA_VERSION,
};
pub use workflow_state_store::WorkflowStateStore;
pub mod workflow_prerequisites;

pub mod daemon_state;

// WI 0142 — Layer 0 wire data for the daemon engine and its frontends.
// Scaffolded by the architecture-design-contract step; filled by
// wire-types-and-dialog-move (see /awman/context/workflow/0142-design.md §4).
pub mod acp_protocol;
pub mod annotations;
pub mod dialog;
pub mod frontend_protocol;
pub mod instance_snapshot;
pub mod launch_metadata;
pub mod leader_verdict;
pub mod secret;

pub mod git_transport;
pub mod workspace;

// WI 0070 — shared Layer 0 vocabulary for native modes, preparation,
// settings profiles, automation and credential updates. Definitions only;
// the layers above own every decision made with them.
pub mod agent_failure;
pub mod agent_policy;
pub mod automation;
pub mod automation_observation;
pub mod credential_update;
pub mod preparation;
pub mod settings_profile;

pub mod automation_records;
pub mod automation_store;

pub mod project;

pub mod skill_warning;

pub mod host_settings_recovery;
pub mod host_settings_report;

pub mod squad_task_editor;

pub mod aw_manifest;
