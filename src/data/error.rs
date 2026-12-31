//! Typed error enum for Layer 0.
//!
//! Higher layers wrap this in their own enums; Layer 0 never depends on
//! higher-layer error types.

use std::path::PathBuf;

use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum DataError {
    #[error(transparent)]
    HostSettingsExclusion(#[from] crate::data::config::host_settings::HostExcludeError),
    #[error("config revision conflict at {path}: expected {expected}, found {actual}")]
    RevisionConflict {
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("incompatible policy for {slug}: {key}: {reason}")]
    IncompatibleRepoPolicy {
        slug: String,
        key: String,
        reason: String,
    },
    #[error(transparent)]
    Project(#[from] crate::data::project::ProjectStoreError),
    #[error("profile path is busy; retry after the concurrent operation finishes")]
    ProfileLockBusy,
    #[error("git root not found for working directory {working_dir}")]
    GitRootNotFound { working_dir: PathBuf },

    #[error("git root resolution failed for {working_dir}: {message}")]
    GitRootResolution {
        working_dir: PathBuf,
        message: String,
    },

    #[error("session not found: {id}")]
    SessionNotFound { id: Uuid },

    #[error("session id collision: {id}")]
    SessionIdCollision { id: Uuid },

    #[error("invalid agent name {name:?}: {reason}")]
    InvalidAgentName { name: String, reason: String },

    /// `runtime.kind` names the removed Docker Sandboxes runtime. `file` is
    /// the config file it was read from; `None` for the environment, whose
    /// variable the key error names.
    #[error("{}{error}", file.as_ref().map(|path| format!("{}: ", path.display())).unwrap_or_default())]
    RetiredRuntime {
        file: Option<PathBuf>,
        /// Boxed: keeps every error that embeds `DataError` small.
        error: Box<crate::data::config::fields::KeyError>,
    },

    #[error("config parse error in {path}: {source}")]
    ConfigParse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("invalid overlay spec '{spec}': {reason}")]
    InvalidOverlaySpec { spec: String, reason: String },

    #[error("config serialize error: {source}")]
    ConfigSerialize {
        #[source]
        source: serde_json::Error,
    },

    #[error("io error at {path}: {}", crate::data::storage_full::io_text(source))]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("home directory cannot be determined")]
    HomeNotFound,

    #[error("sqlite error: {}", crate::data::storage_full::sqlite_text(.0))]
    Sqlite(#[from] rusqlite::Error),

    #[error("workflow step has a missing dependency: step '{step}' depends on '{missing}'")]
    MissingDependency { step: String, missing: String },

    #[error("workflow contains a cycle involving step '{step}'")]
    CyclicDependency { step: String },

    #[error("workflow state error: {0}")]
    WorkflowState(String),

    /// A workflow step names no agent and nothing supplies one.
    #[error(
        "workflow step '{step}' resolves to no agent: it sets no agent, the workflow sets no \
         default agent, and none is configured. Add a workflow-level `agent` field. Available \
         agents: {}",
        if available.is_empty() { "(none)".to_string() } else { available.join(", ") }
    )]
    WorkflowStepWithoutAgent {
        step: String,
        available: Vec<String>,
    },

    /// Two workflow steps that may run at once share one settings profile.
    #[error(transparent)]
    ConcurrentSettingsProfile(Box<ConcurrentSettingsProfile>),

    #[error("Markdown workflow files are no longer supported. Convert to TOML (.toml) or YAML (.yaml/.yml). See docs/05-workflows.md for the current format. File: {}", path.display())]
    MarkdownNoLongerSupported { path: std::path::PathBuf },

    #[error("workflow resume incompatible: {0}")]
    WorkflowResumeIncompatible(String),

    #[error("invalid path {path}: {reason}")]
    InvalidPath { path: PathBuf, reason: String },

    #[error(transparent)]
    MountAuthority(#[from] crate::data::mount_authority::MountAuthorityError),

    /// An invalid, contradictory or unsafe workspace exclusion, or a target
    /// that changed before the container was created.
    #[error(transparent)]
    WorkspaceExclusion(Box<crate::data::workspace::WorkspaceExclusionPlanError>),

    /// The builtin runtime state directory or one of its locks is unusable
    /// (relative path, symlink, wrong owner or permissions).
    #[error("{0}")]
    BuiltinState(String),

    /// Another awman process holds a builtin runtime state lock.
    #[error(
        "builtin runtime is busy: another awman process held {lock} for {waited_secs}s; retry shortly"
    )]
    BuiltinStateBusy { lock: String, waited_secs: u64 },

    /// A `builtin` config block that cannot be honoured for a launch: zero
    /// resources, or a repo network block that would widen the global one.
    #[error("invalid configuration: {0}")]
    BuiltinConfig(String),

    /// A command is not the session owner's.
    #[error("the session's owner lease refuses this command: {0:?}")]
    SessionLease(crate::data::worker::owner_leases::LeaseRefusal),

    #[error("{0}")]
    Other(String),

    /// A legacy database and a current database were both written
    /// independently; neither was copied, merged, renamed or deleted.
    #[error(
        "two awman databases exist and awman will not choose between them: the legacy database {} \
         and the current database {} were written independently. Both were left untouched, \
         including their -wal and -shm files. Stop every awman process, back up both databases \
         (each with its -wal and -shm files), then move the one you do not want to keep, with its \
         -wal and -shm files, to another directory (do not delete it) and run awman again.",
        legacy.display(),
        current.display()
    )]
    StoreMigrationConflict { legacy: PathBuf, current: PathBuf },
}

impl DataError {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        DataError::Io {
            path: path.into(),
            source,
        }
    }

    pub fn config_parse(path: impl Into<PathBuf>, source: serde_json::Error) -> Self {
        DataError::ConfigParse {
            path: path.into(),
            source,
        }
    }

    /// The stable code of a failure that refuses what the user wrote (a
    /// workflow the user must fix before anything runs), reported as
    /// `result.failure.code` with stage `preflight`; `None` for every other
    /// Layer 0 failure, which is internal.
    pub fn refusal_code(&self) -> Option<&'static str> {
        match self {
            DataError::HostSettingsExclusion(_) => Some("host_settings_policy_invalid"),
            DataError::WorkspaceExclusion(e) if e.is_refusal() => {
                Some("workspace_exclusion_invalid")
            }
            DataError::WorkflowStepWithoutAgent { .. } => Some("workflow_step_without_agent"),
            DataError::ConcurrentSettingsProfile(_) => Some("concurrent_settings_profile"),
            DataError::RetiredRuntime { .. } => Some("runtime_removed"),
            _ => None,
        }
    }

    /// The process exit code: 2 (invalid usage) for a refusal, 1 otherwise.
    pub fn exit_code(&self) -> u8 {
        if self.refusal_code().is_some() {
            2
        } else {
            1
        }
    }
}

/// Two workflow steps that may run at once (neither depends on the other)
/// use the same agent with the same settings profile, which serves one agent
/// at a time. The message names both fixes, because a dynamic workflow's
/// leader repairs from it.
#[derive(Debug, thiserror::Error)]
#[error(
    "steps '{first}' and '{second}' can run at the same time, but both use agent \
     '{agent}' with settings profile '{profile}', which serves one agent at a time. Add \
     depends_on = [\"{first}\"] to step '{second}' so they run in order, or give one of \
     them a different agent or settings_profile."
)]
pub struct ConcurrentSettingsProfile {
    pub first: String,
    pub second: String,
    pub agent: String,
    pub profile: String,
}

impl From<crate::data::workspace::WorkspaceExclusionPlanError> for DataError {
    fn from(e: crate::data::workspace::WorkspaceExclusionPlanError) -> Self {
        DataError::WorkspaceExclusion(Box::new(e))
    }
}
