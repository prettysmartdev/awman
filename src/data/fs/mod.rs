//! Filesystem and database concerns for awman.
//!
//! Every direct file or database access in Layer 0 is encapsulated in a typed
//! object here. Higher layers consume these types; they never call
//! `std::fs::*` or `rusqlite::*` directly.

pub mod agent_dirs;
pub mod agent_profiles;
pub mod agent_trust;
pub mod api_command_log;
pub mod api_db;
pub mod api_key_store;
pub mod api_labels;
pub mod api_paths;
pub mod auth_paths;
pub mod command_outputs;
pub mod config_file;
pub mod context_dirs;
pub mod daemon_env;
pub mod daemon_paths;
pub mod daemon_process;
pub mod daemon_sidecar;
pub mod data_paths;
pub mod edit_stage;
pub mod edit_target;
pub mod git_metadata;
pub mod hash;
pub mod id_migration;
pub mod log_dirs;
pub mod overlay_paths;
pub mod panic_log;
pub mod path_guard;
pub mod private_files;
pub mod redaction_key;
pub mod remote_slug;
pub mod repo_file;
pub mod repo_tree;
pub mod run_workflow;
pub mod safe_tree;
pub mod schema_version;
pub mod skill_dirs;
pub mod skill_library;
pub mod squad_paths;
pub mod squad_run_paths;
pub mod squad_verdict;
pub mod task_store;
pub mod work_item_draft;
pub mod work_item_files;
pub mod work_tree;
pub mod workflow_dirs;

pub use agent_dirs::{AgentDirs, DefinitionScope};
pub use api_db::{CommandRecord, SessionRecord, SqliteSessionStore};
pub use api_paths::ApiPaths;
pub use auth_paths::{AgentAuthPaths, AuthPathResolver};
pub use context_dirs::ContextDirResolver;
pub use daemon_env::{
    DaemonEnvStore, EnvPersistence, EnvPersistenceSetting, FallbackReason, NoStore,
};
pub use daemon_paths::DaemonPaths;
pub use daemon_process::{DaemonProcess, ServerMeta};
pub use data_paths::DataPaths;
pub use log_dirs::WorkflowLogPaths;
pub use overlay_paths::OverlayPathResolver;
pub use panic_log::PanicLog;
pub use run_workflow::{
    project_run_workflow, project_workflow_state, RunDag, RunDagNode, RunDagNodeKind,
    RunDagOutcome, RunWorkflow, RunWorkflowUnavailable,
};
pub use skill_dirs::SkillDirs;
pub use squad_paths::{SharedSquadRunLog, SquadPaths, SquadRunLog, SquadRunLogError, SquadRunLogs};
pub use squad_paths::{SharedSquadRunLog as SharedRunLog, SquadRunLogs as RunLogDirectory};
pub use squad_run_paths::SquadRunPaths;
pub use squad_verdict::{
    read_verdict, verdict_path, RunVerdict, VerdictError, RUN_DIR_CONTAINER_PATH, VERDICT_FILE_NAME,
};
pub use task_store::{
    MountScope, Run, RunDetail, RunId, RunStatus, Task, TaskStatus, TaskStore, TaskWorkspace,
};
pub use workflow_dirs::WorkflowDirs;
pub mod phase_tools_cache;
pub mod prerequisite_grants;
pub mod ssh_keys;

pub mod aw_forks;
pub(crate) mod aw_inputs;
