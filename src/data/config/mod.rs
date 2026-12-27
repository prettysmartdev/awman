//! Configuration: one config tree ([`ConfigFile`]) read from the global,
//! repo and squad task files, the key table that defines it ([`fields`]),
//! env/`--set` overrides, typed flag values, and the merged
//! [`EffectiveConfig`].

pub mod agent_definition;
// WI 0142: config-show rows and edit requests as plain data (filled by wire-types-and-dialog-move).
pub mod agents;
pub mod builtin_launch;
pub mod builtin_network;
pub mod builtin_runtime;
pub mod config_json;
pub mod daemon;
pub mod effective;
pub mod env;
pub mod fields;
pub mod file;
pub mod flags;
pub mod host_access;
pub mod host_settings;
pub mod image_source;
pub mod image_source_prompt;
pub mod image_source_setup;
pub mod integrations;
pub mod leader_spec;
pub mod network;
pub mod overlays;
pub mod overrides;
pub mod remote;
pub mod resolved_builtin;
pub mod retired;
pub mod runtime;
pub mod show;
pub mod squad;
pub mod tui;
pub mod units;
pub mod work_items;
pub mod work_servers;
pub mod workflows;
pub mod workspace;
pub mod worktree;

pub use agents::{
    AcpFallback, AgentAuthConfig, AgentAuthMode, AgentsConfig, AuthRefreshConfig, LaunchMode,
    YoloConfig,
};
pub use builtin_network::{
    BuiltinNetworkConfig, BuiltinNetworkSettings, NetworkAllowEntry, NetworkMode,
};
pub use builtin_runtime::BuiltinRuntimeConfig;
pub use daemon::{DaemonConfig, DaemonSettings, Interaction};
pub use effective::{
    AuthRefreshSettings, ConfigLayers, DynamicWorkflowsSource, EffectiveConfig, GuidanceCounts,
    GuidanceEntry, Layer, ResolvedDynamicWorkflows, Sourced,
};
pub use env::{Env, EnvSnapshot};
pub use fields::{ConfigKey, FileKind, KeyError, KeyScope, ValueKind, CONFIG_KEYS};
pub use file::{global_config_path, repo_config_path, task_config_path, ConfigFile};
pub use flags::FlagConfig;
pub use image_source::{
    DockerTlsConfig, ImageSourceKind, ImageSourceSpec, RegistryAuthSource, RegistryHostConfig,
};
pub use overlays::{
    parse_overlay_list, parse_overlay_spec, CollectedOverlays, ContextOverlaySpec, ContextScope,
    DirectorySpec, OverlayPermission, SkillSpec, TypedOverlay,
};
pub use overrides::ConfigOverrides;
pub use remote::{RemoteConfig, RemoteTarget, ResolvedRemoteTarget};
pub use resolved_builtin::{BuiltinProcessConfig, ResolvedBuiltinConfig};
pub use runtime::{
    RuntimeConfig, RuntimeIsolation, RuntimeKind, RuntimeSelection, UnknownRuntimeValue,
};
pub use squad::SquadConfig;
pub use tui::TuiConfig;
pub use work_items::{
    validate_provider_name, LinearWorkItemsConfig, WorkItemConfigError, WorkItemProviderConfig,
    WorkItemSource, WorkItemsConfig,
};
pub use work_servers::{
    normalize_work_server_name, ClaimMode, ImageBudgetConfig, ResolvedWorkServer, WorkServerConfig,
};
pub use workflows::{DynamicConfig, WorkflowsConfig};
pub use workspace::{
    WorkspaceConfig, WorkspaceExclusionKind, WorkspaceExclusionSource, WorkspaceRelativePath,
};
pub use worktree::{MergeFixConfig, OnDirtyMergeTarget, OnMergeFailure, WorktreeConfig};

pub use crate::data::fs::data_paths::AWMAN_HOME;

pub use effective::{MountedRepoPolicy, ProjectConfigSource, ProjectLayer};
