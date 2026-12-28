//! The effective config: built-in defaults → global → repo → task → env →
//! `--set`, merged per leaf.
//!
//! Precedence is encoded once, here:
//!
//! - an object at a non-leaf path recurses (per-leaf merge);
//! - a leaf (scalar, `null`, array, or an object at an `Object`/`StringMap`
//!   row) replaces the lower value, except the two additive rows
//!   (`overlays`, `workflows.dynamic.guidance`), which concatenate in
//!   precedence order and de-duplicate by trimmed value, first occurrence
//!   kept;
//! - a map keyed by user-chosen names (`workServers`, `remote.targets`,
//!   `agents.flags`, …) replaces as a whole when a file sets it;
//! - `null` from env or `--set` resets a leaf to its built-in default; `null`
//!   in a file means "not set here".
//!
//! Env and `--set` arrive as [`ConfigOverrides`] (see `overrides.rs`; parsed by
//! `env.rs`) and are applied leaf by leaf at their concrete path.
//!
//! Some policies are not a plain merge and keep reading the individual
//! layers: the builtin network policy (the trusted layers set a ceiling the
//! repo may only narrow) and workflow prerequisites (repo and task files may
//! narrow, never grant).

#[path = "process_binding.rs"]
pub mod process_binding;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::data::checkout_paths::{
    NamingPolicy, NamingPolicyError, PartSeparator, PrefixSeparator,
};

use crate::data::config::agents::{AcpFallback, AgentAuthMode, LaunchMode};
use crate::data::config::builtin_launch::BuiltinLaunchSettings;
use crate::data::config::builtin_network::{BuiltinNetworkConfig, BuiltinNetworkSettings};
use crate::data::config::builtin_runtime::{BuiltinRuntimeConfig, DEFAULT_STATE_SUBDIR};
use crate::data::config::daemon::{DaemonSettings, Interaction};
use crate::data::config::env::EnvSnapshot;
use crate::data::config::fields::{self, ConfigKey, KeyError, Merge, CONFIG_KEYS};
use crate::data::config::file::ConfigFile;
use crate::data::config::flags::FlagConfig;
use crate::data::config::host_access::{
    parse_host_ports, DEPRECATED_HOST_PORTS_KEY, HOST_PORTS_KEY,
};
use crate::data::config::overrides::ConfigOverrides;
use crate::data::config::remote::ResolvedRemoteTarget;
use crate::data::config::resolved_builtin::ResolvedBuiltinConfig;
use crate::data::config::runtime::{RuntimeSelection, UnknownRuntimeValue};
use crate::data::config::work_items::{
    parse_linear_team_id, WorkItemConfigError, WorkItemProviderConfig, WorkItemSource,
    WorkItemsConfig, DEFAULT_WORK_ITEMS_DIR, DEFAULT_WORK_ITEM_TEMPLATE,
};
use crate::data::config::work_servers::ResolvedWorkServer;
use crate::data::config::workflows::GUIDANCE_MAX_ENTRIES;
use crate::data::config::worktree::{OnDirtyMergeTarget, OnMergeFailure};
use crate::data::error::DataError;

/// The config sources, lowest precedence first (after the built-in
/// defaults, which come from the key table).
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConfigLayers {
    pub project: Option<ProjectLayer>,
    pub mounted_repos: Vec<MountedRepoPolicy>,
    pub global: ConfigFile,
    /// `Default` when not in a repo.
    pub repo: ConfigFile,
    /// A squad task's own file, during that task's evaluation only.
    pub task: Option<ConfigFile>,
    /// Derived `AWMAN_*` variables, resolved by `ConfigOverrides::from_env`.
    pub env: ConfigOverrides,
    /// `--set key=value`, resolved by `ConfigOverrides::parse_set_args`.
    pub set: ConfigOverrides,
}

/// Project metadata is retained by the store, never merged as runtime settings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProjectLayer {
    pub file: ConfigFile,
    pub path: PathBuf,
    pub root: PathBuf,
    pub project_id: crate::data::project::ProjectId,
    pub revision: crate::data::project::ProjectRevision,
    pub setup_source: crate::data::project::SetupSource,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MountedRepoPolicy {
    pub binding: crate::data::project::RepoBindingId,
    pub slug: crate::data::project::RepoSlug,
    pub root: PathBuf,
    pub file: ConfigFile,
}
pub struct ProjectConfigSource<'a> {
    pub record: &'a crate::data::project::ProjectRecord,
    pub repos: Vec<(
        crate::data::project::RepoBindingId,
        crate::data::project::RepoSlug,
        PathBuf,
    )>,
}

impl ConfigLayers {
    fn ordinary_repo(&self) -> Option<&ConfigFile> {
        if self
            .project
            .as_ref()
            .is_some_and(|p| p.setup_source == crate::data::project::SetupSource::Project)
        {
            None
        } else {
            Some(&self.repo)
        }
    }
    /// Load the global file and, with a `git_root`, the repo file; derive the
    /// env layer from `env`; take `set` (`--set`) as given.
    pub fn load(
        env: &EnvSnapshot,
        git_root: Option<&Path>,
        set: ConfigOverrides,
    ) -> Result<Self, DataError> {
        Self::load_with_project(env, git_root, None, set)
    }

    pub fn load_with_project(
        env: &EnvSnapshot,
        git_root: Option<&Path>,
        project: Option<&ProjectConfigSource<'_>>,
        set: ConfigOverrides,
    ) -> Result<Self, DataError> {
        use crate::data::config::file::{global_config_path, repo_config_path, FileKind};
        let global = ConfigFile::load(&global_config_path(env)?, FileKind::Global)?;
        let mut result = Self {
            global,
            set,
            ..Default::default()
        };
        if let Some(source) = project {
            let record = source.record;
            if source.repos.len() != record.metadata.repos.len()
                || source.repos.iter().zip(&record.metadata.repos).any(
                    |((id, slug, root), binding)| {
                        *id != binding.id || slug != &binding.slug || !root.is_absolute()
                    },
                )
            {
                return Err(DataError::Other(
                    "project configuration requires every ordered pinned binding".into(),
                ));
            }
            if record.settings.project.as_ref() != Some(&record.metadata) {
                return Err(DataError::Other(
                    "project settings/metadata mismatch".into(),
                ));
            }
            let mut file = ConfigFile::from_value(record.settings.to_value(), FileKind::Project)?;
            file.project = None;
            result.project = Some(ProjectLayer {
                file,
                path: record.config_path.clone(),
                root: record.dir.clone(),
                project_id: record.metadata.id,
                revision: record.revision.clone(),
                setup_source: record.metadata.setup_source,
            });
            for (binding, slug, root) in &source.repos {
                let path = repo_config_path(root);
                let file = match crate::data::fs::config_file::read_config_file_within(root, &path)?
                {
                    Some(text) => ConfigFile::parse(&text, FileKind::Repo, &path)?,
                    None => ConfigFile::default(),
                };
                if git_root == Some(root.as_path()) {
                    result.repo = if record.metadata.setup_source
                        == crate::data::project::SetupSource::Project
                    {
                        // Work items inherit the primary even with project-owned
                        // setup. Keep other primary settings out of this layer:
                        // consumers also inspect it directly for launch intent.
                        ConfigFile {
                            work_items: file.work_items.clone(),
                            ..Default::default()
                        }
                    } else {
                        file.clone()
                    };
                }
                result.mounted_repos.push(MountedRepoPolicy {
                    binding: *binding,
                    slug: slug.clone(),
                    root: root.clone(),
                    file,
                });
            }
            if record.metadata.setup_source == crate::data::project::SetupSource::PrimaryRepo
                && !source
                    .repos
                    .iter()
                    .any(|(_, _, root)| Some(root.as_path()) == git_root)
            {
                return Err(DataError::Other(
                    "primary config root is not among the project bindings".into(),
                ));
            }
        } else if let Some(root) = git_root {
            let path = repo_config_path(root);
            #[cfg(unix)]
            {
                result.repo =
                    match crate::data::fs::config_file::read_config_file_within(root, &path)? {
                        Some(text) => ConfigFile::parse(&text, FileKind::Repo, &path)?,
                        None => ConfigFile::default(),
                    };
            }
            // Default keeps its existing loader on hosts without the new anchored
            // project reader. Named-project loading never takes this branch.
            #[cfg(not(unix))]
            {
                result.repo = ConfigFile::load(&path, FileKind::Repo)?;
            }
        }
        result.refresh_env(env)?;
        Ok(result)
    }

    /// Rebuild environment map-name discovery after installing a task or reloading files.
    pub fn refresh_env(&mut self, env: &EnvSnapshot) -> Result<(), DataError> {
        let mut files = vec![&self.global];
        files.extend(self.project.as_ref().map(|p| &p.file));
        files.extend(self.ordinary_repo());
        files.extend(self.task.as_ref());
        self.env = env_overrides(env, &files)?;
        Ok(())
    }

    /// The map keys present in these layers' files under `section` (a map
    /// path such as `workServers` or `remote.targets`), for splitting `*`
    /// segments of env names.
    pub fn map_names(&self, section: &str) -> Vec<String> {
        let mut files = vec![&self.global];
        files.extend(self.project.as_ref().map(|p| &p.file));
        files.extend(self.ordinary_repo());
        files.extend(self.task.as_ref());
        map_names(&files, section)
    }
}

/// The map keys under `section` in `files`, de-duplicated, in order.
pub fn map_names(files: &[&ConfigFile], section: &str) -> Vec<String> {
    let segments: Vec<&str> = section.split('.').collect();
    let mut names: Vec<String> = fields::builtin_member_names(section)
        .iter()
        .map(|n| (*n).to_string())
        .collect();
    for file in files {
        let value = file.to_value();
        if let Some(object) = get_path(&value, &segments).and_then(Value::as_object) {
            for name in object.keys() {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
    }
    names
}

/// The env layer: every `AWMAN_*` config variable in `env`, resolved against
/// the key table by `ConfigOverrides::from_env` (`env.rs`). Map entries bind
/// to the names already present in `files`; a name only the environment uses
/// creates a new entry.
pub fn env_overrides(
    env: &EnvSnapshot,
    files: &[&ConfigFile],
) -> Result<ConfigOverrides, DataError> {
    ConfigOverrides::from_env(env, |section| map_names(files, section)).map_err(|e| match e {
        // A retired runtime from the environment names its variable, which
        // must be cleared: no file edit can override it.
        KeyError::RetiredRuntime { path, value, .. } => DataError::RetiredRuntime {
            file: None,
            error: Box::new(KeyError::RetiredRuntime {
                env_var: runtime_kind_env_var(env),
                path,
                value,
            }),
        },
        e => DataError::Other(e.to_string()),
    })
}

/// The `AWMAN_*` variable that sets `runtime.kind` in `env`, if any is set.
pub fn runtime_kind_env_var(env: &EnvSnapshot) -> Option<String> {
    env.config_vars()
        .into_iter()
        .filter(|(_, raw)| !raw.trim().is_empty())
        .map(|(var, _)| var)
        .find(|var| {
            fields::resolve_env(var, &|_: &str| Vec::new())
                .is_some_and(|resolved| resolved.path == "runtime.kind")
        })
}

/// Where an effective value came from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Default,
    Global,
    Project,
    Repo,
    Task,
    Env,
    Set,
    /// A per-invocation flag (`--leader`); not a config layer, but a source
    /// a resolved dynamic-workflow value can report.
    Flag,
}

impl Layer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Global => "global",
            Self::Project => "project",
            Self::Repo => "repo",
            Self::Task => "task",
            Self::Env => "env",
            Self::Set => "set",
            Self::Flag => "flag",
        }
    }

    /// The file a layer is read from, for messages; `None` for non-file
    /// layers.
    pub fn file(self) -> Option<&'static str> {
        match self {
            Self::Global => Some("<AWMAN_HOME>/config.json"),
            Self::Project => Some("<config home>/projects/<directory>/config.json"),
            Self::Repo => Some(".awman/config.json"),
            Self::Task => Some("the squad task config.json"),
            _ => None,
        }
    }

    /// Label a key and where the user set it: `workflows.dynamic.<field> in
    /// .awman/config.json`, `--leader`, `AWMAN_…`, `--set`.
    pub fn describe(self, field: &str) -> String {
        match self {
            Self::Flag => "--leader".into(),
            Self::Env => format!("workflows.dynamic.{field} (environment)"),
            Self::Set => format!("workflows.dynamic.{field} (--set)"),
            Self::Default => format!("workflows.dynamic.{field} (default)"),
            _ => format!(
                "workflows.dynamic.{field} in {}",
                self.file().unwrap_or_default()
            ),
        }
    }
}

/// The resolved dynamic-workflow source; one of the config [`Layer`]s or
/// the `--leader` flag.
pub type DynamicWorkflowsSource = Layer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced<T> {
    pub value: T,
    pub source: Layer,
}

/// Invalid effective naming setting and its supplying layer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{key} (set in {layer:?} config): {source}")]
pub struct WorktreeNamingConfigError {
    pub key: &'static str,
    pub layer: Layer,
    #[source]
    pub source: NamingPolicyError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuidanceEntry {
    pub text: String,
    pub source: Layer,
}

/// Guidance entries per layer, after trimmed de-duplication.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuidanceCounts {
    pub project: usize,
    pub global: usize,
    pub repo: usize,
    pub task: usize,
    pub overrides: usize,
}

/// `workflows.dynamic` resolved, with attribution retained for views and
/// diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDynamicWorkflows {
    pub default_leader: Option<Sourced<String>>,
    /// Always non-empty when set. A higher layer's map replaces the lower.
    pub agents_to_models: Option<Sourced<HashMap<String, Vec<String>>>>,
    pub guidance: Vec<GuidanceEntry>,
    pub guidance_counts: GuidanceCounts,
}

impl ResolvedDynamicWorkflows {
    pub fn guidance_texts(&self) -> Option<Vec<String>> {
        (!self.guidance.is_empty()).then(|| {
            self.guidance
                .iter()
                .map(|entry| entry.text.clone())
                .collect()
        })
    }
}

/// Resolved live credential-refresh settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthRefreshSettings {
    pub enabled: bool,
    pub threshold: Duration,
    pub tick: Duration,
}

impl AuthRefreshSettings {
    pub fn from_config(config: &ConfigFile) -> Self {
        let refresh = config
            .agents
            .as_ref()
            .and_then(|a| a.auth.as_ref())
            .and_then(|a| a.refresh.as_ref());
        Self {
            enabled: refresh.and_then(|r| r.enabled).unwrap_or(true),
            threshold: refresh
                .and_then(|r| r.threshold.as_ref())
                .map_or(Duration::from_secs(20 * 60), |d| d.to_duration()),
            tick: refresh
                .and_then(|r| r.tick.as_ref())
                .map_or(Duration::from_secs(60), |d| d.to_duration()),
        }
    }
}

/// The merged view of every config source, plus the invocation's flags and
/// environment snapshot. Access goes through methods so callers cannot
/// bypass the merge.
#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    layers: ConfigLayers,
    merged: ConfigFile,
    merged_value: Value,
    provenance: BTreeMap<String, Layer>,
    flags: FlagConfig,
    env: EnvSnapshot,
}

impl Default for EffectiveConfig {
    fn default() -> Self {
        Self::resolve(
            ConfigLayers::default(),
            FlagConfig::default(),
            EnvSnapshot::empty(),
        )
        .expect("the built-in defaults resolve")
    }
}

impl EffectiveConfig {
    /// Merge `layers` over the built-in defaults.
    ///
    /// Fails when the merged result is invalid (e.g. more than 50 guidance
    /// entries across layers, or an override value of the wrong type).
    pub fn resolve(
        layers: ConfigLayers,
        flags: FlagConfig,
        env: EnvSnapshot,
    ) -> Result<Self, DataError> {
        for overrides in [&layers.env, &layers.set] {
            if let Some((path, _)) = overrides.iter().find(|(path, _)| {
                path == "workItems.providers"
                    || path.starts_with("workItems.providers.")
                    || path == "project"
                    || path.starts_with("project.")
            }) {
                return Err(DataError::Other(format!(
                    "{path} cannot be supplied by environment variables or --set; use the appropriate configuration file or typed project operation"
                )));
            }
        }
        use fields::FileKind;
        for (file, kind) in [
            (Some(&layers.global), FileKind::Global),
            (Some(&layers.repo), FileKind::Repo),
            (layers.task.as_ref(), FileKind::Task),
        ] {
            if let Some(file) = file {
                fields::validate_document(&file.to_value(), kind)
                    .map_err(|e| DataError::Other(e.to_string()))?;
            }
        }
        if let Some(project) = &layers.project {
            if project.file.project.is_some() {
                return Err(DataError::Other(
                    "effective project layer must not contain metadata".into(),
                ));
            }
            fields::validate_document(&project.file.to_value(), FileKind::Project)
                .map_err(|e| DataError::Other(e.to_string()))?;
        }
        for policy in &layers.mounted_repos {
            fields::validate_document(&policy.file.to_value(), FileKind::Repo).map_err(|e| {
                DataError::IncompatibleRepoPolicy {
                    slug: policy.slug.to_string(),
                    key: "config".into(),
                    reason: e.to_string(),
                }
            })?;
        }
        let (merged_value, provenance) = merge(&layers)?;
        // A name that differs from another only by `-` versus `_` would give
        // one env name two members; reject it across layers and overrides.
        fields::validate_map_names(&merged_value).map_err(|e| DataError::Other(e.to_string()))?;
        let merged: ConfigFile = serde_json::from_value(merged_value.clone())
            .map_err(|e| DataError::Other(format!("effective config is invalid: {e}")))?;
        // The network block is per-layer policy (ceiling + narrowing), so a
        // per-leaf merge of it is meaningless; each file validated its own.
        let mut check = merged.clone();
        if let Some(builtin) = check.runtime.as_mut().and_then(|r| r.builtin.as_mut()) {
            builtin.network = None;
        }
        check.validate_semantics()?;
        super::network::validate_network_config(
            &merged
                .daemon
                .clone()
                .unwrap_or_default()
                .network
                .unwrap_or_default(),
        )
        .map_err(DataError::Other)?;
        let result = Self {
            layers,
            merged,
            merged_value,
            provenance,
            flags,
            env,
        };
        // Named projects validate policy intersections at config admission, in both setup modes.
        if result.layers.project.is_some() {
            result.project_policy_checks()?;
        }
        Ok(result)
    }

    pub(crate) fn provenance_snapshot(&self) -> BTreeMap<String, Layer> {
        self.provenance.clone()
    }
    pub(crate) fn with_provenance_snapshot(mut self, provenance: BTreeMap<String, Layer>) -> Self {
        self.provenance = provenance;
        self
    }
    pub fn skills_setup_dir(&self) -> Option<&str> {
        self.merged
            .skills
            .as_ref()
            .and_then(|skills| skills.setup_dir.as_deref())
    }
    pub fn setup_source(&self) -> Option<crate::data::project::SetupSource> {
        self.layers.project.as_ref().map(|p| p.setup_source)
    }
    pub fn project_revision(&self) -> Option<&crate::data::project::ProjectRevision> {
        self.layers.project.as_ref().map(|p| &p.revision)
    }
    pub fn path_base<'a>(&'a self, key: &str, repo_root: &'a Path) -> &'a Path {
        // Local item directories follow the primary repository independently
        // of the source used to build images and load workflows.
        if key == "workItems.dir" || key == "workItems.template" {
            return repo_root;
        }
        if let Some(project) = &self.layers.project {
            if self.source_of(key) == Layer::Project
                || project.setup_source == crate::data::project::SetupSource::Project
            {
                return &project.root;
            }
        }
        repo_root
    }
    pub fn validate_setup_paths(
        &self,
        repo_root: &Path,
        setup_root: &Path,
    ) -> Result<(), DataError> {
        let path = self.dockerfile_path(repo_root);
        let relative = relative_setup_path(&path, setup_root).filter(|_| {
            !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        });
        let Some(relative) = relative else {
            return Err(DataError::Other(format!(
                "runtime.dockerfile supplied by the {} layer resolves to {}, outside selected setup root {}; correct runtime.dockerfile in that layer (use a relative path from its base or an absolute path inside the allowed root), or remove that override to inherit",
                self.source_of("runtime.dockerfile").as_str(),
                path.display(),
                setup_root.display()
            )));
        };
        // Use the admitted root's spelling for the no-follow walk. Resolving
        // the full path here would hide links in setup-controlled components.
        let checked_path = setup_root.join(relative);
        crate::data::fs::config_file::refuse_symlinks_below(setup_root, &checked_path)
            .map_err(|e| DataError::Other(format!(
                "runtime.dockerfile supplied by the {} layer resolves to {}; allowed setup root {}: {e}; replace linked path components with an in-root path, or remove the supplying override",
                self.source_of("runtime.dockerfile").as_str(), path.display(), setup_root.display()
            )))
    }
    /// All untrusted policy sources, primary exactly once.
    fn policy_files(&self) -> Vec<(&str, &ConfigFile)> {
        let mut files = Vec::new();
        if let Some(project) = &self.layers.project {
            files.push(("project", &project.file));
        }
        if self.layers.mounted_repos.is_empty() {
            files.push(("repo", &self.layers.repo));
        } else {
            for policy in &self.layers.mounted_repos {
                files.push((policy.slug.as_str(), &policy.file));
            }
        }
        files
    }
    fn project_policy_checks(&self) -> Result<(), DataError> {
        self.resolve_network_policies()?;
        for (slug, file) in self.policy_files() {
            file.validate_semantics()
                .map_err(|e| DataError::IncompatibleRepoPolicy {
                    slug: slug.into(),
                    key: "config".into(),
                    reason: e.to_string(),
                })?;
        }
        Ok(())
    }

    /// Shorthand for global + repo files and no overrides.
    pub fn from_files(
        global: ConfigFile,
        repo: ConfigFile,
        flags: FlagConfig,
        env: EnvSnapshot,
    ) -> Result<Self, DataError> {
        Self::resolve(
            ConfigLayers {
                global,
                repo,
                ..Default::default()
            },
            flags,
            env,
        )
    }

    /// The same merge with different invocation flags.
    pub fn with_flags(mut self, flags: FlagConfig) -> Self {
        self.flags = flags;
        self
    }

    /// The same merge with a different environment snapshot (paths and
    /// process variables only; the env *layer* is part of [`ConfigLayers`]).
    pub fn with_env(mut self, env: EnvSnapshot) -> Self {
        self.env = env;
        self
    }

    /// The merged config, defaults applied.
    pub fn config(&self) -> &ConfigFile {
        &self.merged
    }

    /// The merged config as JSON (for `config show` / `GET /v1/config`).
    pub fn value(&self) -> &Value {
        &self.merged_value
    }

    /// The source layers.
    pub fn layers(&self) -> &ConfigLayers {
        &self.layers
    }

    /// Which layer set the effective value at a concrete path (a leaf, or a
    /// map entry). [`Layer::Default`] when no layer set it.
    pub fn source_of(&self, path: &str) -> Layer {
        let mut current = path;
        loop {
            if let Some(layer) = self.provenance.get(current) {
                return *layer;
            }
            match current.rsplit_once('.') {
                Some((parent, _)) => current = parent,
                None => return Layer::Default,
            }
        }
    }

    /// The merged JSON with every sensitive leaf masked (`••••` + last 4).
    pub fn masked_value(&self) -> Value {
        let mut value = self.merged_value.clone();
        mask_sensitive(&mut value, "", "");
        value
    }

    pub fn flags(&self) -> &FlagConfig {
        &self.flags
    }

    pub fn env(&self) -> &EnvSnapshot {
        &self.env
    }

    fn agents(&self) -> crate::data::config::agents::AgentsConfig {
        self.merged.agents.clone().unwrap_or_default()
    }

    /// Host-settings policy inputs after the normal catalogue merge.
    pub fn host_settings(&self) -> super::host_settings::HostSettingsConfig {
        self.agents().host_settings.unwrap_or_default()
    }

    /// The flat ordered union of every layer's workspace exclusion entries.
    /// Planning reads the raw layers instead, to keep per-mount sources.
    pub fn workspace(&self) -> super::workspace::WorkspaceConfig {
        self.merged.workspace.clone().unwrap_or_default()
    }

    /// The model override (flag only).
    pub fn model(&self) -> Option<String> {
        self.flags.model.clone()
    }

    /// The agent: `--agent` > `agents.default`.
    pub fn agent(&self) -> Option<String> {
        self.flags.agent.clone().or_else(|| self.agents().default)
    }

    /// `agents.yolo.disallowedTools`.
    pub fn yolo_disallowed_tools(&self) -> Vec<String> {
        self.agents()
            .yolo
            .and_then(|y| y.disallowed_tools)
            .unwrap_or_default()
    }

    /// Extra launch arguments for `agent`: `--agent-flag` when `agent` is
    /// the one this invocation selects, else `agents.flags.<agent>`.
    pub fn agent_flags(&self, agent: &str) -> Vec<String> {
        if let Some(values) = self.flags.agent_flags.as_ref() {
            if self.agent().as_deref() == Some(agent) {
                return values.clone();
            }
        }
        self.agents()
            .flags
            .and_then(|map| map.get(agent).cloned())
            .unwrap_or_default()
    }

    /// `agents.programStatus.enabled` (WI 0141): parse OSC 7501 reports and let
    /// them supersede silence detection. `false` keeps silence detection only.
    pub fn program_status_enabled(&self) -> bool {
        self.agents()
            .program_status
            .and_then(|p| p.enabled)
            .unwrap_or(true)
    }

    /// `tui.programStatus.emit` (WI 0141): emit OSC 7501 from the TUI to its
    /// own terminal when the terminal answers the feature probe.
    pub fn tui_program_status_emit(&self) -> bool {
        self.merged
            .tui
            .as_ref()
            .and_then(|t| t.program_status.as_ref())
            .and_then(|p| p.emit)
            .unwrap_or(true)
    }

    /// `tui.backend`, with the key-table default applied.
    pub fn tui_backend(&self) -> crate::data::config::tui::TuiBackend {
        self.merged
            .tui
            .as_ref()
            .and_then(|tui| tui.backend)
            .unwrap_or_default()
    }

    /// `tui.integrations.<name>.enabled`, resolved independently per
    /// integration and defaulting to automatic detection.
    pub fn integration_switch(&self, name: &str) -> crate::data::config::tui::IntegrationSwitch {
        self.merged
            .tui
            .as_ref()
            .map(|tui| tui.integration_switch(name))
            .unwrap_or_default()
    }

    /// `tui.scrollbackLines`.
    pub fn scrollback_lines(&self) -> usize {
        self.merged
            .tui
            .as_ref()
            .and_then(|t| t.scrollback_lines)
            .unwrap_or(10_000)
    }

    /// `agents.stuckTimeout`.
    pub fn agent_stuck_timeout(&self) -> Duration {
        self.agents()
            .stuck_timeout
            .map_or(Duration::from_secs(30), |d| d.to_duration())
    }

    /// `agents.automation.*` (WI 0070): the startup, cancel and output-drain
    /// budgets a launch snapshots, resolved over every config source with
    /// the key-table defaults applied. Fails when the merged drain budget
    /// exceeds the merged cancel budget.
    pub fn automation_timeouts(
        &self,
    ) -> Result<crate::data::config::agents::AutomationTimeouts, DataError> {
        self.agents().automation.unwrap_or_default().resolve()
    }

    /// `agents.launchMode`.
    pub fn launch_mode(&self) -> LaunchMode {
        self.agents().launch_mode.unwrap_or_default()
    }

    /// `agents.acpFallback`.
    pub fn acp_fallback(&self) -> AcpFallback {
        self.agents().acp_fallback.unwrap_or_default()
    }

    /// `agents.auth.mode`.
    pub fn auth_mode(&self) -> AgentAuthMode {
        self.agents().auth.and_then(|a| a.mode).unwrap_or_default()
    }

    /// `agents.auth.refresh.*`. `enabled: false` restores env-variable
    /// credential delivery.
    pub fn auth_refresh(&self) -> AuthRefreshSettings {
        AuthRefreshSettings::from_config(&self.merged)
    }

    /// `--remote-session` > `AWMAN_REMOTE_SESSION`.
    pub fn remote_session(&self) -> Option<String> {
        self.flags
            .remote_session
            .clone()
            .or_else(|| self.env.remote_session().map(str::to_string))
    }

    /// `--headless` (flag only; daemon interaction defaults are
    /// `daemon.features.*.interaction`).
    pub fn headless(&self) -> bool {
        self.flags.headless.unwrap_or(false)
    }

    /// `runtime.kind`. The key table has already refused an unknown spelling
    /// and both retired Docker Sandboxes spellings (from files, environment
    /// and `--set`) before any layer reached here, so this is always `Ok`;
    /// the `Result` keeps the engine's error path.
    pub fn runtime_selection(&self) -> Result<RuntimeSelection, UnknownRuntimeValue> {
        Ok(self
            .merged
            .runtime
            .as_ref()
            .and_then(|r| r.kind)
            .unwrap_or_default())
    }

    /// `runtime.builtin` merged per leaf, defaults applied, without
    /// `network` (the enforced network policy is [`Self::builtin_network`]).
    pub fn builtin_runtime(&self) -> BuiltinRuntimeConfig {
        let merged = self
            .merged
            .runtime
            .as_ref()
            .and_then(|r| r.builtin.clone())
            .unwrap_or_default();
        BuiltinRuntimeConfig {
            network: None,
            ..merged
        }
    }

    /// Every builtin-runtime setting the engine boundary needs, validated.
    pub fn builtin_settings(&self) -> Result<ResolvedBuiltinConfig, DataError> {
        let builtin = self.builtin_runtime();
        builtin
            .validate_image_sources()
            .map_err(DataError::BuiltinConfig)?;
        let launch = self.builtin_launch_settings()?;
        let builder_enabled = builtin.builder_enabled();
        let process = self.builtin_process_settings()?;
        Ok(ResolvedBuiltinConfig {
            state_dir: process.state_dir,
            ambient_overrides: process.ambient_overrides,
            test_isolation: process.test_isolation,
            launch,
            image_source: builtin.image_source,
            images: builtin.images,
            registries: builtin.registries,
            builder_enabled,
        })
    }

    /// The builtin network policy: the trusted layers (global file, env,
    /// `--set`) set the ceiling and the repo block may only narrow it.
    pub fn builtin_network(&self) -> Result<BuiltinNetworkSettings, String> {
        self.resolve_network_policies().map_err(|e| e.to_string())
    }

    /// The host ports an agent of this session may use (`network.hostPorts`),
    /// without the builtin runtime's network mode: the list as a runtime that
    /// has no such mode sees it. For builtin use [`Self::builtin_network`].
    ///
    /// The deprecated spelling was never read outside builtin, so a
    /// repository entry in it that the trusted layers do not list is dropped
    /// here; in the new key it is an error.
    pub fn host_ports(&self) -> Result<Vec<u16>, String> {
        let ceiling = self
            .layers
            .host_ports_ceiling()
            .map(serde_json::from_value::<Vec<u16>>)
            .transpose()
            .map_err(|e| format!("{HOST_PORTS_KEY}: {e}"))?
            .unwrap_or_default();
        let ceiling = parse_host_ports(&ceiling)?;
        let mut allowed = ceiling.clone();
        for (slug, file) in self.policy_files() {
            if let Some(port) = file
                .new_host_ports()
                .into_iter()
                .flatten()
                .find(|port| !ceiling.contains(port))
            {
                return Err(format!(
                    "{slug} {HOST_PORTS_KEY} port {port} is not authorised by the global \
                     {HOST_PORTS_KEY}"
                ));
            }
            if let Some(ports) = file.host_ports() {
                allowed.retain(|port| ports.contains(port));
            }
        }
        Ok(allowed.into_iter().collect())
    }

    fn resolve_network_policies(&self) -> Result<BuiltinNetworkSettings, DataError> {
        let ceiling: Option<BuiltinNetworkConfig> = self
            .trusted_network_value()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| DataError::BuiltinConfig(format!("runtime.builtin.network: {e}")))?;
        let mut result = BuiltinNetworkConfig::resolve(ceiling.as_ref(), None)
            .map_err(DataError::BuiltinConfig)?;
        for (slug, file) in self.policy_files() {
            let mut block = file
                .runtime
                .as_ref()
                .and_then(|r| r.builtin.as_ref())
                .and_then(|b| b.network.clone());
            if let Some(ports) = file.host_ports() {
                block.get_or_insert_with(Default::default).host_ports = Some(ports.clone());
            }
            let next = BuiltinNetworkConfig::resolve(ceiling.as_ref(), block.as_ref()).map_err(
                |reason| DataError::IncompatibleRepoPolicy {
                    slug: slug.into(),
                    key: "runtime.builtin.network".into(),
                    reason,
                },
            )?;
            use super::builtin_network::NetworkMode;
            if next.mode == NetworkMode::None || result.mode == NetworkMode::None {
                result.mode = NetworkMode::None;
                result.allow.clear();
                result.host_ports.clear();
            } else {
                if next.mode == NetworkMode::Allowlist {
                    if result.mode == NetworkMode::Public {
                        result.allow = next.allow.clone();
                    } else {
                        let mut intersection = Vec::new();
                        for a in &result.allow {
                            for b in &next.allow {
                                let within = |a: &super::builtin_network::NetworkAllowEntry, b: &super::builtin_network::NetworkAllowEntry| {
                                use super::builtin_network::NetworkAllowEntry;
                                match b { NetworkAllowEntry::Domain(_) => a == b, NetworkAllowEntry::Suffix(parent) => a.name() == parent || a.name().ends_with(&format!(".{parent}")) }
                            };
                                let candidate = if within(a, b) {
                                    Some(a)
                                } else if within(b, a) {
                                    Some(b)
                                } else {
                                    None
                                };
                                if let Some(c) = candidate {
                                    if !intersection.contains(c) {
                                        intersection.push(c.clone());
                                    }
                                }
                            }
                        }
                        result.allow = intersection;
                    }
                    result.mode = NetworkMode::Allowlist;
                }
                result.host_ports.retain(|p| next.host_ports.contains(p));
            }
        }
        Ok(result)
    }

    /// The global file's `runtime.builtin.network` with env and `--set`
    /// network leaves applied over it.
    fn trusted_network_value(&self) -> Option<Value> {
        const PREFIX: &str = "runtime.builtin.network.";
        let mut value = self
            .layers
            .global
            .runtime
            .as_ref()
            .and_then(|r| r.builtin.as_ref())
            .and_then(|b| b.network.as_ref())
            .map(|n| serde_json::to_value(n).expect("network serializes"));
        for (path, v) in self.layers.env.iter().chain(self.layers.set.iter()) {
            // The port list has two spellings; it is resolved per layer below.
            if path == DEPRECATED_HOST_PORTS_KEY {
                continue;
            }
            if let Some(leaf) = path.strip_prefix(PREFIX) {
                let object = value.get_or_insert_with(|| Value::Object(Default::default()));
                if v.is_null() {
                    object.as_object_mut().map(|o| o.remove(leaf));
                } else {
                    object[leaf] = v.clone();
                }
            }
        }
        if let Some(object) = value.as_mut().and_then(Value::as_object_mut) {
            object.remove("hostPorts");
        }
        if let Some(ports) = self.layers.host_ports_ceiling() {
            value.get_or_insert_with(|| Value::Object(Default::default()))["hostPorts"] = ports;
        }
        value
    }

    /// The sizing and network policy of one builtin launch for this session.
    pub fn builtin_launch_settings(&self) -> Result<BuiltinLaunchSettings, DataError> {
        let builtin = self.builtin_runtime();
        builtin
            .validate_resources()
            .map_err(DataError::BuiltinConfig)?;
        let network = self.builtin_network().map_err(DataError::BuiltinConfig)?;
        Ok(BuiltinLaunchSettings {
            vcpus: builtin.vcpus_or_default(),
            memory_mib: builtin.memory_mib_or_default(),
            root_disk_mib: builtin.root_disk_mib_or_default(),
            mount_quota_mib: builtin.mount_quota_mib_or_default(),
            network,
        })
    }

    /// The process-wide builtin settings runtime detection needs.
    pub fn builtin_process_settings(
        &self,
    ) -> Result<crate::data::config::resolved_builtin::BuiltinProcessConfig, DataError> {
        Ok(
            crate::data::config::resolved_builtin::BuiltinProcessConfig {
                state_dir: self.builtin_state_dir()?,
                ambient_overrides: self.env.ambient_msb_overrides(),
                test_isolation: crate::data::config::env::test_isolation_active()
                    && !self.env.test_builtin(),
            },
        )
    }

    /// `runtime.builtin.stateDir`, else `<data home>/builtin`.
    pub fn builtin_state_dir(&self) -> Result<PathBuf, DataError> {
        if let Some(dir) = self.builtin_runtime().state_dir {
            return Ok(dir);
        }
        Ok(crate::data::fs::data_paths::data_home(&self.env)?.join(DEFAULT_STATE_SUBDIR))
    }

    /// `runtime.baseImage`.
    pub fn base_image(&self) -> Option<String> {
        self.merged
            .runtime
            .as_ref()
            .and_then(|r| r.base_image.clone())
    }

    /// `runtime.dockerfile` resolved against `git_root`.
    pub fn dockerfile_path(&self, git_root: &Path) -> PathBuf {
        let dockerfile = self
            .merged
            .runtime
            .as_ref()
            .and_then(|r| r.dockerfile.clone())
            .unwrap_or_else(|| "Dockerfile.dev".into());
        resolve_under(self.path_base("runtime.dockerfile", git_root), &dockerfile)
    }

    /// `workItems.dir` resolved against `git_root`.
    pub fn work_items_dir(&self, git_root: &Path) -> PathBuf {
        let dir = self
            .merged
            .work_items
            .as_ref()
            .and_then(|w| w.dir.clone())
            .unwrap_or_else(|| DEFAULT_WORK_ITEMS_DIR.into());
        resolve_under(self.path_base("workItems.dir", git_root), &dir)
    }

    /// The authorized root that confines local item reads and creation. An
    /// absolute project override may select the project folder explicitly;
    /// every other directory remains confined to the primary checkout.
    pub fn work_items_root(&self, git_root: &Path) -> PathBuf {
        self.work_item_path_root(&self.work_items_dir(git_root), git_root)
    }

    /// Confine each work-item path independently (templates can live outside
    /// the item directory, but still need an authorized root).
    pub fn work_item_path_root(&self, path: &Path, git_root: &Path) -> PathBuf {
        if let Some(project) = &self.layers.project {
            if path.starts_with(&project.root) {
                return project.root.clone();
            }
        }
        git_root.to_path_buf()
    }

    /// Only the sibling's work-item source and directory participate in workflow
    /// candidate lookup. No environment, project, task or runtime settings merge.
    pub fn sibling_work_items(
        &self,
        repo_file: &ConfigFile,
    ) -> (Result<WorkItemSource, WorkItemConfigError>, PathBuf) {
        let repo = repo_file.work_items.as_ref();
        let global = self.layers.global.work_items.as_ref();
        let source = repo
            .and_then(|w| w.source.clone())
            .or_else(|| global.and_then(|w| w.source.clone()))
            .unwrap_or_default();
        let source = match &source {
            WorkItemSource::Invalid(value) => Err(WorkItemConfigError::UnknownSource {
                value: value.clone(),
            }),
            WorkItemSource::Http { name } => self.work_item_providers().and_then(|p| {
                if p.contains_key(name) {
                    Ok(source.clone())
                } else {
                    Err(WorkItemConfigError::UnknownProvider { name: name.clone() })
                }
            }),
            _ => Ok(source),
        };
        let dir = repo
            .and_then(|w| w.dir.as_deref())
            .filter(|dir| !dir.is_empty())
            .or_else(|| {
                global
                    .and_then(|w| w.dir.as_deref())
                    .filter(|dir| !dir.is_empty())
            })
            .unwrap_or(DEFAULT_WORK_ITEMS_DIR);
        (source, PathBuf::from(dir))
    }

    pub fn sibling_github_repository(
        &self,
        repo_file: &ConfigFile,
    ) -> Option<crate::data::work_item_ref::GithubRepository> {
        let repository = |file: &ConfigFile| {
            file.work_items
                .as_ref()
                .and_then(|w| w.github.as_ref())
                .and_then(|g| g.repository.clone())
        };
        repository(repo_file)
            .or_else(|| repository(&self.layers.global))
            .and_then(|s| super::work_items::parse_github_repository_setting(&s).ok())
    }

    /// `workItems.template` resolved against `git_root`, else
    /// `<work items dir>/0000-template.md`.
    pub fn work_items_template(&self, git_root: &Path) -> PathBuf {
        match &self.merged.work_items {
            Some(WorkItemsConfig {
                template: Some(template),
                ..
            }) => resolve_under(self.path_base("workItems.template", git_root), template),
            _ => self
                .work_items_dir(git_root)
                .join(DEFAULT_WORK_ITEM_TEMPLATE),
        }
    }

    /// The effective GitHub issues repository. `None` means bare
    /// GitHub numbers use the primary repository's origin.
    pub fn github_repository(&self) -> Option<crate::data::work_item_ref::GithubRepository> {
        let repository = self
            .merged
            .work_items
            .as_ref()?
            .github
            .as_ref()?
            .repository
            .as_deref()?;
        super::work_items::parse_github_repository_setting(repository).ok()
    }

    pub fn work_item_source(&self) -> Result<WorkItemSource, WorkItemConfigError> {
        let source = self
            .merged
            .work_items
            .as_ref()
            .and_then(|work_items| work_items.source.clone())
            .unwrap_or_default();
        match &source {
            WorkItemSource::Invalid(value) => Err(WorkItemConfigError::UnknownSource {
                value: value.clone(),
            }),
            WorkItemSource::Http { name } => {
                let providers = self.work_item_providers()?;
                if providers.contains_key(name) {
                    Ok(source)
                } else {
                    Err(WorkItemConfigError::UnknownProvider { name: name.clone() })
                }
            }
            _ => Ok(source),
        }
    }

    /// `workItems.linear.teamId`, lowercased; `None` when unset. Only creating
    /// a Linear issue needs it.
    pub fn linear_team_id(&self) -> Result<Option<String>, WorkItemConfigError> {
        self.merged
            .work_items
            .as_ref()
            .and_then(|work_items| work_items.linear.as_ref())
            .and_then(|linear| linear.team_id.as_deref())
            .map(parse_linear_team_id)
            .transpose()
    }

    /// Trusted provider definitions from the loaded global file only.
    pub fn work_item_providers(
        &self,
    ) -> Result<BTreeMap<String, WorkItemProviderConfig>, WorkItemConfigError> {
        let providers = self
            .layers
            .global
            .work_items
            .as_ref()
            .and_then(|work_items| work_items.providers.clone())
            .unwrap_or_default();
        for (name, provider) in &providers {
            provider.validate(name)?;
        }
        Ok(providers)
    }

    /// Deferred configuration problems that work-item operations will also
    /// return as typed errors. Loading remains possible so users can repair
    /// an unknown source without losing the rest of their configuration.
    pub fn load_warnings(&self) -> Vec<String> {
        self.work_item_source()
            .err()
            .map(|error| vec![format!("workItems.source: {error}")])
            .unwrap_or_default()
    }

    /// `workflows.maxConcurrentSteps` (`None` = unlimited).
    pub fn max_concurrent_steps(&self) -> Option<usize> {
        self.merged
            .workflows
            .as_ref()
            .and_then(|w| w.max_concurrent_steps)
    }

    /// Assemble and validate the independently resolved naming settings.
    pub fn worktree_naming_policy(&self) -> Result<NamingPolicy, WorktreeNamingConfigError> {
        let naming = self
            .merged
            .worktree
            .as_ref()
            .and_then(|w| w.naming.as_ref())
            .expect("naming defaults are present");
        let error = |key, source| WorktreeNamingConfigError {
            key,
            layer: self.source_of(key),
            source,
        };
        let prefix_separator: PrefixSeparator = naming
            .prefix_separator
            .as_deref()
            .expect("prefix separator default")
            .parse()
            .map_err(|e| error("worktree.naming.prefixSeparator", e))?;
        let part_separator: PartSeparator = naming
            .part_separator
            .as_deref()
            .expect("part separator default")
            .parse()
            .map_err(|e| error("worktree.naming.partSeparator", e))?;
        let prefix = naming.prefix.as_deref().expect("prefix default");
        NamingPolicy::new(prefix, prefix_separator, part_separator).map_err(|e| {
            // Name the setting that makes this combination invalid. When a
            // separator set in another layer than the prefix is what breaks
            // an otherwise usable prefix (global `refs` + `.`, repo `/`),
            // point at that separator and its file, not at the prefix's.
            let prefix_layer = self.source_of("worktree.naming.prefix");
            let blame = |key: &str| {
                let layer = self.source_of(key);
                layer != Layer::Default && layer != prefix_layer
            };
            let key = if blame("worktree.naming.prefixSeparator")
                && PrefixSeparator::ALL.iter().any(|s| {
                    s.parse()
                        .is_ok_and(|s| NamingPolicy::new(prefix, s, part_separator).is_ok())
                }) {
                "worktree.naming.prefixSeparator"
            } else if blame("worktree.naming.partSeparator")
                && PartSeparator::ALL.iter().any(|s| {
                    s.parse()
                        .is_ok_and(|s| NamingPolicy::new(prefix, prefix_separator, s).is_ok())
                })
            {
                "worktree.naming.partSeparator"
            } else {
                "worktree.naming.prefix"
            };
            error(key, e)
        })
    }

    /// `worktree.onDirtyMergeTarget`, when a layer sets it. `None` otherwise,
    /// so the frontend class default (interactive: ask; headless: its own)
    /// applies.
    pub fn worktree_on_dirty_merge_target(&self) -> Option<OnDirtyMergeTarget> {
        if self.source_of("worktree.onDirtyMergeTarget") == Layer::Default {
            return None;
        }
        self.merged
            .worktree
            .as_ref()
            .and_then(|w| w.on_dirty_merge_target)
    }

    /// `worktree.mergeFix.onFailure`, when a layer sets it (see above).
    pub fn worktree_merge_fix_on_failure(&self) -> Option<OnMergeFailure> {
        if self.source_of("worktree.mergeFix.onFailure") == Layer::Default {
            return None;
        }
        self.merged
            .worktree
            .as_ref()
            .and_then(|w| w.merge_fix.as_ref())
            .and_then(|m| m.on_failure)
    }

    /// `worktree.mergeFix.promptTemplate`, relative to the git root.
    pub fn worktree_merge_fix_prompt_template(&self) -> Option<String> {
        self.merged
            .worktree
            .as_ref()
            .and_then(|w| w.merge_fix.as_ref())
            .and_then(|m| m.prompt_template.clone())
    }

    /// Every `daemon` leaf with defaults applied.
    pub fn daemon(&self) -> DaemonSettings {
        let mut settings =
            DaemonSettings::from_merged(&self.merged.daemon.clone().unwrap_or_default());
        settings.worker.work_servers = self.work_servers();
        settings
    }

    /// Work servers present in the effective config, with built-in defaults
    /// applied to `enabled`, `claim` and `maxConcurrentJobs`.
    pub fn work_servers(&self) -> BTreeMap<String, ResolvedWorkServer> {
        self.merged
            .work_servers
            .as_ref()
            .into_iter()
            .flat_map(|servers| servers.iter())
            .map(|(name, config)| (name.clone(), config.resolved()))
            .collect()
    }

    /// Whether this TUI invocation is configured to host a worker.
    pub fn tui_worker_enabled(&self) -> bool {
        self.merged
            .tui
            .as_ref()
            .and_then(|tui| tui.worker.as_ref())
            .and_then(|worker| worker.enabled)
            .unwrap_or(false)
    }

    /// Named network listeners with built-in defaults applied.
    pub fn network_listeners(
        &self,
    ) -> std::collections::BTreeMap<String, crate::data::config::daemon::ListenerSettings> {
        self.daemon().network.listeners
    }

    /// `daemon.features.worker.push.workDirs.allow`.
    pub fn worker_push_work_dirs(&self) -> Vec<String> {
        self.daemon().worker.push_work_dirs
    }

    /// `daemon.features.worker.push.workDirs.roots`.
    pub fn worker_push_work_dir_roots(&self) -> Vec<String> {
        self.daemon().worker.push_work_dir_roots
    }

    /// `daemon.features.worker.push.interaction` and `.allowOverride`.
    pub fn worker_push_interaction(&self) -> (Interaction, bool) {
        let worker = self.daemon().worker;
        (worker.push_interaction, worker.push_allow_override)
    }

    /// `name`, else `remote.default`, resolved to a configured target.
    pub fn remote_target(&self, name: Option<&str>) -> Result<ResolvedRemoteTarget, DataError> {
        self.merged
            .remote
            .clone()
            .unwrap_or_default()
            .resolve_target(name)
    }

    /// Workflow prerequisite policy: global (with env and `--set` leaves,
    /// the trusted layers) → repo (narrow only) → task file (narrow only) →
    /// a stored task policy → flags.
    pub fn prerequisite_policy(
        &self,
        context: super::workflows::PrerequisiteResolveContext,
    ) -> super::workflows::PrerequisitePolicy {
        use super::workflows::{PrerequisitePolicy, PrerequisitePolicyLayers, PrerequisitesConfig};
        let prerequisites = |file: &ConfigFile| -> Option<PrerequisitesConfig> {
            file.workflows
                .as_ref()
                .and_then(|w| w.prerequisites.clone())
        };
        let trusted = self.trusted_prerequisites();
        let named = self.layers.project.is_some();
        let mut narrowed = self.trusted_prerequisite_policy(context);
        for (_, file) in self.policy_files() {
            if let Some(config) = prerequisites(file) {
                let restricted = PrerequisitePolicy::resolve(PrerequisitePolicyLayers {
                    global: trusted.as_ref(),
                    repo: Some(&config),
                    task_file: None,
                    task: None,
                    flags: &Default::default(),
                    context,
                });
                use super::workflows::CredentialUse;
                let rank = |use_: CredentialUse| match use_ {
                    CredentialUse::Deny => 0,
                    CredentialUse::Ask => 1,
                    CredentialUse::Allow => 2,
                };
                if rank(restricted.git_identity.use_) < rank(narrowed.git_identity.use_) {
                    narrowed.git_identity = restricted.git_identity;
                }
                if rank(restricted.ssh.use_) < rank(narrowed.ssh.use_) {
                    narrowed.ssh = restricted.ssh;
                }
                if rank(restricted.github_token.use_) < rank(narrowed.github_token.use_) {
                    narrowed.github_token = restricted.github_token;
                }
                if config.preflight == Some(super::workflows::PreflightMode::Warn) {
                    narrowed.preflight = super::workflows::PreflightMode::Warn;
                }
                if restricted.unresolved == Some(super::workflows::UnresolvedMode::Fail) {
                    narrowed.unresolved = restricted.unresolved;
                }
            }
        }
        let repo = prerequisites(&self.layers.repo);
        let task = self.layers.task.as_ref().and_then(prerequisites);
        let mut result = PrerequisitePolicy::resolve(PrerequisitePolicyLayers {
            global: trusted.as_ref(),
            task_file: task.as_ref(),
            repo: repo.as_ref(),
            task: self.flags.stored_prerequisite_policy.as_ref(),
            flags: &self.flags.prerequisites,
            context,
        });
        if named {
            use super::workflows::CredentialUse;
            let rank = |use_: CredentialUse| match use_ {
                CredentialUse::Deny => 0,
                CredentialUse::Ask => 1,
                CredentialUse::Allow => 2,
            };
            if rank(narrowed.git_identity.use_) < rank(result.git_identity.use_) {
                result.git_identity = narrowed.git_identity;
            }
            if rank(narrowed.ssh.use_) < rank(result.ssh.use_) {
                result.ssh = narrowed.ssh;
            }
            if rank(narrowed.github_token.use_) < rank(result.github_token.use_) {
                result.github_token = narrowed.github_token;
            }
            if narrowed.unresolved == Some(super::workflows::UnresolvedMode::Fail) {
                result.unresolved = narrowed.unresolved;
            }
            if narrowed.preflight == super::workflows::PreflightMode::Warn {
                result.preflight = narrowed.preflight;
            }
        }
        result
    }

    /// The operator's ceiling: the trusted global layers alone, with no
    /// repository, task file, stored task or flags. A request from a remote
    /// client or a work server may not grant beyond it, and nothing a
    /// repository says may lift one of its denies for such a request.
    pub fn trusted_prerequisite_policy(
        &self,
        context: super::workflows::PrerequisiteResolveContext,
    ) -> super::workflows::PrerequisitePolicy {
        use super::workflows::{PrerequisitePolicy, PrerequisitePolicyLayers};
        let trusted = self.trusted_prerequisites();
        PrerequisitePolicy::resolve(PrerequisitePolicyLayers {
            global: trusted.as_ref(),
            task_file: None,
            repo: None,
            task: None,
            flags: &Default::default(),
            context,
        })
    }

    /// The global file's `workflows.prerequisites` with env and `--set`
    /// prerequisite leaves applied over it.
    fn trusted_prerequisites(&self) -> Option<super::workflows::PrerequisitesConfig> {
        const PREFIX: &str = "workflows.prerequisites.";
        let mut value = self
            .layers
            .global
            .workflows
            .as_ref()
            .and_then(|w| w.prerequisites.as_ref())
            .map(|p| serde_json::to_value(p).expect("prerequisites serialize"));
        for (path, v) in self.layers.env.iter().chain(self.layers.set.iter()) {
            if let Some(leaf) = path.strip_prefix(PREFIX) {
                let root = value.get_or_insert_with(|| Value::Object(Default::default()));
                set_path(root, &leaf.split('.').collect::<Vec<_>>(), v.clone());
            }
        }
        value.and_then(|v| serde_json::from_value(v).ok())
    }

    /// `workflows.dynamic`, attributed: `--leader` > the layer that set
    /// `defaultLeader`; the map from the highest layer that set it; guidance
    /// from every layer in precedence order, de-duplicated.
    pub fn dynamic_workflows(&self) -> Result<ResolvedDynamicWorkflows, DataError> {
        let dynamic = self
            .merged
            .workflows
            .as_ref()
            .and_then(|w| w.dynamic.clone())
            .unwrap_or_default();
        let default_leader = match self.flags.leader.clone() {
            Some(value) => Some(Sourced {
                value,
                source: Layer::Flag,
            }),
            None => dynamic.default_leader.map(|value| Sourced {
                value,
                source: self.source_of("workflows.dynamic.defaultLeader"),
            }),
        };
        let agents_to_models = dynamic
            .agents_to_models
            .filter(|map| !map.is_empty())
            .map(|map| Sourced {
                source: self.source_of("workflows.dynamic.agentsToModels"),
                value: map.into_iter().collect(),
            });
        // Re-attribute each merged guidance entry to the first layer that
        // contributed it.
        let mut sources: Vec<(String, Layer)> = Vec::new();
        let layer_guidance = |file: &ConfigFile| -> Vec<String> {
            file.workflows
                .as_ref()
                .and_then(|w| w.dynamic.as_ref())
                .and_then(|d| d.guidance.clone())
                .unwrap_or_default()
        };
        for (layer, entries) in [
            (Layer::Global, layer_guidance(&self.layers.global)),
            (
                Layer::Project,
                self.layers
                    .project
                    .as_ref()
                    .map(|p| layer_guidance(&p.file))
                    .unwrap_or_default(),
            ),
            (
                Layer::Repo,
                self.layers
                    .ordinary_repo()
                    .map(layer_guidance)
                    .unwrap_or_default(),
            ),
            (
                Layer::Task,
                self.layers
                    .task
                    .as_ref()
                    .map(layer_guidance)
                    .unwrap_or_default(),
            ),
        ] {
            sources.extend(entries.into_iter().map(|e| (e.trim().to_string(), layer)));
        }
        let mut counts = GuidanceCounts::default();
        let guidance: Vec<GuidanceEntry> = dynamic
            .guidance
            .unwrap_or_default()
            .into_iter()
            .map(|text| {
                let source = sources
                    .iter()
                    .find(|(t, _)| *t == text.trim())
                    .map_or(Layer::Set, |(_, l)| *l);
                match source {
                    Layer::Global => counts.global += 1,
                    Layer::Project => counts.project += 1,
                    Layer::Repo => counts.repo += 1,
                    Layer::Task => counts.task += 1,
                    _ => counts.overrides += 1,
                }
                GuidanceEntry { text, source }
            })
            .collect();
        Ok(ResolvedDynamicWorkflows {
            default_leader,
            agents_to_models,
            guidance,
            guidance_counts: counts,
        })
    }
}

/// Compare setup paths lexically, accepting Windows' ordinary and canonical
/// drive/UNC prefixes without resolving any component beneath the root.
fn relative_setup_path<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    if let Ok(relative) = path.strip_prefix(root) {
        return Some(relative);
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut path_parts = path.components();
        let mut root_parts = root.components();
        let same_prefix = match (path_parts.next(), root_parts.next()) {
            (Some(Component::Prefix(a)), Some(Component::Prefix(b))) => {
                match (a.kind(), b.kind()) {
                    (
                        Prefix::Disk(a) | Prefix::VerbatimDisk(a),
                        Prefix::Disk(b) | Prefix::VerbatimDisk(b),
                    ) => a == b,
                    (
                        Prefix::UNC(a, b) | Prefix::VerbatimUNC(a, b),
                        Prefix::UNC(c, d) | Prefix::VerbatimUNC(c, d),
                    ) => a == c && b == d,
                    _ => false,
                }
            }
            _ => false,
        };
        if !same_prefix || !root_parts.all(|part| path_parts.next() == Some(part)) {
            return None;
        }
        Some(path_parts.as_path())
    }
    #[cfg(not(windows))]
    None
}

#[cfg(all(test, windows))]
mod setup_path_tests {
    use super::relative_setup_path;
    use std::path::Path;

    #[test]
    fn ordinary_and_verbatim_setup_prefixes_preserve_the_relative_tail() {
        for (ordinary, verbatim) in [
            (r"C:\setup", r"\\?\C:\setup"),
            (r"\\server\share\setup", r"\\?\UNC\server\share\setup"),
        ] {
            for root in [ordinary, verbatim] {
                for path_root in [ordinary, verbatim] {
                    let path = Path::new(path_root).join(r"future\Dockerfile.dev");
                    assert_eq!(
                        relative_setup_path(&path, Path::new(root)),
                        Some(Path::new(r"future\Dockerfile.dev")),
                        "{} within {root}",
                        path.display()
                    );
                }
            }
        }
    }

    #[test]
    fn prefix_equivalence_does_not_admit_other_roots_or_devices() {
        for (path, root) in [
            (r"C:\setup-sibling\Dockerfile.dev", r"\\?\C:\setup"),
            (r"D:\setup\Dockerfile.dev", r"\\?\C:\setup"),
            (
                r"\\server\other\setup\Dockerfile.dev",
                r"\\?\UNC\server\share\setup",
            ),
            (
                r"\\other\share\setup\Dockerfile.dev",
                r"\\?\UNC\server\share\setup",
            ),
            (r"\\.\C:\setup\Dockerfile.dev", r"\\?\C:\setup"),
        ] {
            assert_eq!(relative_setup_path(Path::new(path), Path::new(root)), None);
            assert_eq!(relative_setup_path(Path::new(root), Path::new(path)), None);
        }
    }
}

fn resolve_under(git_root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        git_root.join(p)
    }
}

// ---------------------------------------------------------------------------
// The merge
// ---------------------------------------------------------------------------

/// The built-in defaults as one document: every row's default at its path;
/// `*` rows contribute only an empty map at their map's path.
pub fn default_document() -> Value {
    let mut doc = Value::Object(Default::default());
    for key in CONFIG_KEYS {
        if key.scope == fields::KeyScope::ProjectMeta {
            continue;
        }
        let segments: Vec<&str> = key.path.split('.').collect();
        match segments.iter().position(|s| *s == "*") {
            Some(star) => {
                if get_path(&doc, &segments[..star]).is_none() {
                    set_path(
                        &mut doc,
                        &segments[..star],
                        Value::Object(Default::default()),
                    );
                }
            }
            None => set_path(&mut doc, &segments, key.default_value()),
        }
    }
    let name = super::network::DEFAULT_LISTENER;
    for leaf in ["enabled", "listen", "transport", "features", "tlsSans"] {
        set_path(
            &mut doc,
            &["daemon", "network", "listeners", name, leaf],
            super::network::builtin_leaf(name, leaf).unwrap(),
        );
    }
    doc
}

fn get_path<'a>(doc: &'a Value, segments: &[&str]) -> Option<&'a Value> {
    segments.iter().try_fold(doc, |v, s| v.get(*s))
}

fn set_path(doc: &mut Value, segments: &[&str], value: Value) {
    let mut current = doc;
    for (i, segment) in segments.iter().enumerate() {
        if !current.is_object() {
            *current = Value::Object(Default::default());
        }
        let object = current.as_object_mut().expect("just made an object");
        if i + 1 == segments.len() {
            object.insert((*segment).to_string(), value);
            return;
        }
        current = object
            .entry((*segment).to_string())
            .or_insert_with(|| Value::Object(Default::default()));
    }
}

fn row_for(pattern: &str) -> Option<&'static ConfigKey> {
    CONFIG_KEYS.iter().find(|k| k.path == pattern)
}

fn is_map_level(pattern: &str) -> bool {
    let star = if pattern.is_empty() {
        "*".to_string()
    } else {
        format!("{pattern}.*")
    };
    CONFIG_KEYS
        .iter()
        .any(|k| k.path == star || k.path.starts_with(&format!("{star}.")))
}

/// Named maps whose entries are resolved independently rather than replaced
/// as a whole. A repo that configures one TUI integration must not silently
/// reset every other integration the global file configured, so each
/// `tui.integrations.<name>` block merges by name, and inside a block each
/// top-level setting (`enabled` and the integration's own keys) takes the
/// highest layer that sets it.
const PER_ENTRY_MAPS: &[&str] = &["tui.integrations", "agents.hostSettings.overrides"];

/// Merge one layer's [`PER_ENTRY_MAPS`] map into `target`, entry by entry and
/// within an entry setting by setting, recording provenance per setting.
fn merge_per_entry(
    target: &mut Value,
    path: &str,
    incoming: &Value,
    layer: Layer,
    provenance: &mut BTreeMap<String, Layer>,
) {
    let Some(entries) = incoming.as_object() else {
        return;
    };
    for (name, entry) in entries {
        if entry.is_null() {
            continue;
        }
        let entry_path = child(path, name);
        let Some(settings) = entry.as_object() else {
            // Not an object: the key-table walker rejects this in a file, so
            // keep the old whole-value behaviour rather than guess.
            let segments: Vec<&str> = entry_path.split('.').collect();
            set_path(target, &segments, entry.clone());
            provenance.insert(entry_path, layer);
            continue;
        };
        if settings.is_empty() {
            // An empty block still declares the integration.
            let segments: Vec<&str> = entry_path.split('.').collect();
            if get_path(target, &segments).is_none() {
                set_path(target, &segments, entry.clone());
            }
            continue;
        }
        for (setting, value) in settings {
            if value.is_null() {
                continue;
            }
            let setting_path = child(&entry_path, setting);
            let segments: Vec<&str> = setting_path.split('.').collect();
            set_path(target, &segments, value.clone());
            let prefix = format!("{setting_path}.");
            provenance.retain(|p, _| !p.starts_with(&prefix));
            provenance.insert(setting_path, layer);
        }
    }
}

fn child(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}.{segment}")
    }
}

/// Merge every layer over the defaults; returns the document and, per
/// concrete path, the layer that set it.
fn merge(layers: &ConfigLayers) -> Result<(Value, BTreeMap<String, Layer>), DataError> {
    let mut doc = default_document();
    let mut provenance = BTreeMap::new();
    let files = [
        (Layer::Global, Some(&layers.global)),
        (Layer::Project, layers.project.as_ref().map(|p| &p.file)),
        (
            Layer::Repo,
            if layers
                .project
                .as_ref()
                .is_some_and(|p| p.setup_source == crate::data::project::SetupSource::Project)
            {
                None
            } else {
                Some(&layers.repo)
            },
        ),
        (Layer::Task, layers.task.as_ref()),
    ];
    for (layer, file) in files {
        if let Some(file) = file {
            let mut value = file.to_value();
            fold_host_ports(file, &mut value);
            merge_file(&mut doc, &value, "", "", layer, &mut provenance);
        }
    }
    if let Some(project) = &layers.project {
        // Work-item selection is independent of the image/workflow setup source.
        // Rebuild the whole block so every leaf has the same precedence and
        // provenance; provider definitions retain their global-only validation.
        doc["workItems"] = default_document()["workItems"].clone();
        provenance.retain(|path, _| !path.starts_with("workItems."));
        for (layer, file) in [
            (Layer::Global, Some(&layers.global)),
            (Layer::Repo, Some(&layers.repo)),
            (Layer::Project, Some(&project.file)),
            (Layer::Task, layers.task.as_ref()),
        ] {
            if let Some(items) = file.and_then(|f| f.work_items.as_ref()) {
                let mut value = serde_json::to_value(items).expect("work item settings serialize");
                for key in ["dir", "template"] {
                    if value[key].as_str() == Some("") {
                        value.as_object_mut().expect("settings object").remove(key);
                    }
                }
                merge_file(
                    &mut doc,
                    &serde_json::json!({"workItems": value}),
                    "",
                    "",
                    layer,
                    &mut provenance,
                );
            }
        }
    }
    for (layer, overrides) in [(Layer::Env, &layers.env), (Layer::Set, &layers.set)] {
        for (path, value) in overrides.iter() {
            if super::retired::is_retired_squad_setting(path) {
                super::retired::warn_squad_ignored(std::slice::from_ref(path));
                continue;
            }
            if super::retired::is_retired_override(path) {
                super::retired::warn_ignored(std::slice::from_ref(path));
                continue;
            }
            if path == HOST_PORTS_KEY || path == DEPRECATED_HOST_PORTS_KEY {
                continue;
            }
            apply_override(&mut doc, path, value.clone(), layer, &mut provenance)?;
        }
        if let Some(found) = overrides.deprecated_host_ports() {
            found.warn(&format!("the {} configuration", layer.as_str()));
        }
        if let Some(value) = overrides.host_ports() {
            apply_override(
                &mut doc,
                HOST_PORTS_KEY,
                value.clone(),
                layer,
                &mut provenance,
            )?;
        }
    }
    fill_map_defaults(&mut doc, &mut provenance);
    let guidance = get_path(&doc, &["workflows", "dynamic", "guidance"])
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if guidance > GUIDANCE_MAX_ENTRIES {
        return Err(DataError::Other(format!(
            "workflows.dynamic.guidance has {guidance} entries across the global, repo and task \
             config files and overrides; the limit is {GUIDANCE_MAX_ENTRIES}"
        )));
    }
    Ok((doc, provenance))
}

/// Present one file's host ports under `network.hostPorts`, whichever key the
/// file uses, so the merged value and its source are those of the list in use.
fn fold_host_ports(file: &ConfigFile, value: &mut Value) {
    if file.deprecated_host_ports().is_none() {
        return;
    }
    let ports = serde_json::json!(file.host_ports());
    set_path(value, &["network", "hostPorts"], ports);
    if let Some(network) = value
        .pointer_mut("/runtime/builtin/network")
        .and_then(Value::as_object_mut)
    {
        network.remove("hostPorts");
    }
}

/// Give every existing named-map entry the table defaults of its leaves
/// (`workServers.prod.enabled` → `true`), reported with default provenance.
/// A wildcard row never invents an entry; it only completes existing ones.
fn fill_map_defaults(doc: &mut Value, provenance: &mut BTreeMap<String, Layer>) {
    for key in CONFIG_KEYS {
        let Some((map_path, leaf)) = key.path.split_once(".*.") else {
            continue;
        };
        let default = key.default_value();
        if leaf.contains('*') || map_path.contains('*') || default.is_null() {
            continue;
        }
        let map_segments: Vec<&str> = map_path.split('.').collect();
        let leaf_segments: Vec<&str> = leaf.split('.').collect();
        let Some(names) = get_path(doc, &map_segments)
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect::<Vec<_>>())
        else {
            continue;
        };
        for name in names {
            let mut full: Vec<&str> = map_segments.clone();
            full.push(&name);
            full.extend(&leaf_segments);
            if get_path(doc, &full).is_some_and(|v| !v.is_null()) {
                continue;
            }
            if get_path(doc, &full[..map_segments.len() + 1]).is_some_and(Value::is_object) {
                let value = if map_path == "daemon.network.listeners" {
                    super::network::builtin_leaf(&name, leaf).unwrap_or_else(|| default.clone())
                } else {
                    default.clone()
                };
                set_path(doc, &full, value);
                provenance.insert(full.join("."), Layer::Default);
            }
        }
    }
}

fn merge_file(
    target: &mut Value,
    incoming: &Value,
    concrete: &str,
    pattern: &str,
    layer: Layer,
    provenance: &mut BTreeMap<String, Layer>,
) {
    let Some(object) = incoming.as_object() else {
        return;
    };
    for (name, value) in object {
        if value.is_null() {
            // `null` in a file means "not set here".
            continue;
        }
        let path = child(concrete, name);
        let child_pattern = child(pattern, name);
        if let Some(key) = row_for(&child_pattern) {
            set_leaf(target, &path, key, value.clone(), layer, provenance);
        } else if PER_ENTRY_MAPS.contains(&child_pattern.as_str()) {
            merge_per_entry(target, &path, value, layer, provenance);
        } else if is_map_level(&child_pattern) {
            // A map keyed by user-chosen names replaces as a whole.
            let segments: Vec<&str> = path.split('.').collect();
            set_path(target, &segments, value.clone());
            let prefix = format!("{path}.");
            provenance.retain(|p, _| !p.starts_with(&prefix));
            provenance.insert(path.clone(), layer);
        } else {
            merge_file(target, value, &path, &child_pattern, layer, provenance);
        }
    }
}

/// Set one leaf (by concrete path) with the leaf rule: replace, or
/// concatenate and de-duplicate for additive rows.
fn set_leaf(
    target: &mut Value,
    path: &str,
    key: &ConfigKey,
    value: Value,
    layer: Layer,
    provenance: &mut BTreeMap<String, Layer>,
) {
    // A reset of an exclusion list affects only its own layer: it never
    // removes what another layer contributed.
    if value.is_null() && key.path.starts_with("workspace.excluded") {
        return;
    }
    let segments: Vec<&str> = path.split('.').collect();
    if value.is_null() {
        let default = if segments.len() == 5 && segments[..3] == ["daemon", "network", "listeners"]
        {
            super::network::builtin_leaf(segments[3], segments[4])
                .unwrap_or_else(|| key.default_value())
        } else {
            key.default_value()
        };
        set_path(target, &segments, default);
        provenance.remove(path);
        return;
    }
    let value = if key.merge == Merge::Concat {
        let mut items: Vec<Value> = get_path(target, &segments)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        items.extend(value.as_array().cloned().unwrap_or_default());
        let mut seen = HashSet::new();
        items.retain(|v| seen.insert(v.as_str().map(str::trim).unwrap_or_default().to_string()));
        Value::Array(items)
    } else {
        value
    };
    set_path(target, &segments, value);
    provenance.insert(path.to_string(), layer);
}

fn apply_override(
    target: &mut Value,
    path: &str,
    value: Value,
    layer: Layer,
    provenance: &mut BTreeMap<String, Layer>,
) -> Result<(), DataError> {
    let resolved = fields::resolve(path).map_err(|e| DataError::Other(e.to_string()))?;
    fields::validate_value(resolved.key, &value).map_err(|e| DataError::Other(e.to_string()))?;
    if path == "workItems.source" {
        let raw = value.as_str().unwrap_or_default();
        crate::data::config::work_items::WorkItemSource::parse(raw)
            .map_err(|e| DataError::Other(e.to_string()))?;
    }
    if path == "workItems.linear.teamId" {
        if let Some(raw) = value.as_str() {
            parse_linear_team_id(raw).map_err(|e| DataError::Other(format!("{path}: {e}")))?;
        }
    }
    if path == "workItems.github.repository" {
        if let Some(raw) = value.as_str() {
            super::work_items::parse_github_repository_setting(raw)
                .map_err(|e| DataError::Other(format!("{path}: {e}")))?;
        }
    }
    set_leaf(target, path, resolved.key, value, layer, provenance);
    Ok(())
}

fn mask_sensitive(value: &mut Value, concrete: &str, pattern: &str) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let map_level = is_map_level(pattern);
    for (name, child_value) in object.iter_mut() {
        let path = child(concrete, name);
        let child_pattern = if map_level {
            child(pattern, "*")
        } else {
            child(pattern, name)
        };
        if let Some(key) = row_for(&child_pattern) {
            if key.sensitive {
                if let Some(s) = child_value.as_str() {
                    *child_value = Value::String(mask(s));
                }
            }
        } else {
            mask_sensitive(child_value, &path, &child_pattern);
        }
    }
}

/// `••••` plus the last four characters (all bullets for short values).
pub fn mask(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "••••".into();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("••••{tail}")
}
