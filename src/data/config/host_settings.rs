//! Host-settings exclusion path validation.

use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HostExcludePath(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostExcludeError {
    Empty,
    Absolute {
        entry: String,
    },
    Component {
        entry: String,
    },
    Backslash {
        entry: String,
    },
    Control {
        entry: String,
    },
    Comma {
        entry: String,
    },
    Whitespace {
        entry: String,
    },
    Pattern {
        entry: String,
    },
    TooLong {
        entry: String,
    },
    TooMany {
        count: usize,
    },
    Duplicate {
        entry: String,
    },
    Overlap {
        inner: String,
        outer: String,
    },
    OutsideRoots {
        entry: String,
        key: String,
        source: PolicySource,
        roots: Vec<String>,
    },
}
impl std::error::Error for HostExcludeError {}
impl std::fmt::Display for HostExcludeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("exclusion is empty; enter a literal HOME-relative path"),
            Self::TooMany { count } => write!(f, "{count} exclusions exceed the maximum of {}; remove entries", HostExcludePath::MAX_ENTRIES),
            Self::Duplicate { entry } => write!(f, "exclusion {entry:?} is repeated; remove the duplicate"),
            Self::Overlap { inner, outer } => write!(f, "exclusion {inner:?} is inside {outer:?}; keep only the containing path"),
            Self::OutsideRoots { entry, key, source, roots } => write!(f, "exclusion {entry:?} from {key} ({source}) is outside this agent's settings roots [{}]; choose a path under one of those roots", roots.join(", ")),
            Self::Absolute { entry } | Self::Component { entry } | Self::Backslash { entry } | Self::Control { entry } | Self::Comma { entry } | Self::Whitespace { entry } | Self::Pattern { entry } | Self::TooLong { entry } => write!(f, "invalid exclusion {entry:?}; use a literal HOME-relative path, at most {} bytes, without patterns, traversal, backslashes, control characters, commas or surrounding whitespace", HostExcludePath::MAX_BYTES),
        }
    }
}

impl HostExcludePath {
    pub const MAX_ENTRIES: usize = 64;
    pub const MAX_BYTES: usize = 1024;

    pub fn parse(raw: &str) -> Result<Self, HostExcludeError> {
        let entry = || raw.to_owned();
        let error = if raw.is_empty() {
            Some(HostExcludeError::Empty)
        } else if raw.len() > Self::MAX_BYTES {
            Some(HostExcludeError::TooLong { entry: entry() })
        } else if raw.trim() != raw {
            Some(HostExcludeError::Whitespace { entry: entry() })
        } else if raw.starts_with(['/', '~']) || raw.as_bytes().get(1) == Some(&b':') {
            Some(HostExcludeError::Absolute { entry: entry() })
        } else if raw.contains('\\') {
            Some(HostExcludeError::Backslash { entry: entry() })
        } else if raw.chars().any(char::is_control) {
            Some(HostExcludeError::Control { entry: entry() })
        } else if raw.contains(',') {
            Some(HostExcludeError::Comma { entry: entry() })
        } else if raw.chars().any(|ch| "*?[]!".contains(ch)) {
            Some(HostExcludeError::Pattern { entry: entry() })
        } else if raw.split('/').any(|part| matches!(part, "" | "." | "..")) {
            Some(HostExcludeError::Component { entry: entry() })
        } else {
            None
        };
        if let Some(error) = error {
            return Err(error);
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn parse_list(raw: &[String]) -> Result<Vec<Self>, HostExcludeError> {
        if raw.len() > Self::MAX_ENTRIES {
            return Err(HostExcludeError::TooMany { count: raw.len() });
        }
        let mut paths: Vec<Self> = Vec::new();
        for entry in raw {
            let path = Self::parse(entry)?;
            if let Some(other) = paths
                .iter()
                .find(|other| other.covers(path.as_path()) || path.covers(other.as_path()))
            {
                if other == &path {
                    return Err(HostExcludeError::Duplicate {
                        entry: entry.clone(),
                    });
                }
                let (inner, outer) = if other.covers(path.as_path()) {
                    (&path, other)
                } else {
                    (other, &path)
                };
                return Err(HostExcludeError::Overlap {
                    inner: inner.as_str().into(),
                    outer: outer.as_str().into(),
                });
            }
            paths.push(path);
        }
        Ok(paths)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
    pub fn covers(&self, home_relative: &Path) -> bool {
        home_relative.starts_with(self.as_path())
    }
    pub fn is_within(&self, root: &Path) -> bool {
        self.as_path().starts_with(root)
    }
}

impl TryFrom<String> for HostExcludePath {
    type Error = HostExcludeError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<HostExcludePath> for String {
    fn from(value: HostExcludePath) -> Self {
        value.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_paths_are_literal_and_component_scoped() {
        let path = HostExcludePath::parse(".codex/plugins").unwrap();
        assert!(path.covers(Path::new(".codex/plugins/cache")));
        assert!(!path.covers(Path::new(".codex/plugins-extra")));
        for invalid in [
            "", "/x", "C:/x", "~/x", "a/../b", "a//b", "a\\b", "a/*", "a,!b", " a", "a/.",
        ] {
            assert!(HostExcludePath::parse(invalid).is_err(), "{invalid:?}");
        }
        assert!(HostExcludePath::parse_list(&["a/b".into(), "a".into()]).is_err());
    }
}

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use super::effective::{EffectiveConfig, Layer};
use super::units::Size;
use crate::data::error::DataError;

/// Finite copy limits shared by all host-settings delivery routes.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostSettingsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<Size>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overrides: Option<BTreeMap<String, HostSettingsOverride>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostSettingsOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<Size>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entries: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
}

impl HostSettingsConfig {
    pub fn validate(&self) -> Result<(), DataError> {
        validate_limits(self.max_bytes.as_ref().map(Size::bytes), self.max_entries)?;
        for (agent, value) in self.overrides.iter().flatten() {
            validate_limits(value.max_bytes.as_ref().map(Size::bytes), value.max_entries)?;
            if let Some(exclude) = &value.exclude {
                HostExcludePath::parse_list(exclude).map_err(|e| {
                    DataError::Other(format!(
                        "agents.hostSettings.overrides.{agent}.exclude: {e}"
                    ))
                })?;
            }
        }
        Ok(())
    }
}

fn validate_limits(bytes: Option<u64>, entries: Option<u64>) -> Result<(), DataError> {
    if bytes.is_some_and(|n| !(HostCopyPolicy::MIN_BYTES..=HostCopyPolicy::MAX_BYTES).contains(&n))
    {
        return Err(DataError::Other(
            "host settings maxBytes must be between 1KiB and 64GiB".into(),
        ));
    }
    if entries
        .is_some_and(|n| !(HostCopyPolicy::MIN_ENTRIES..=HostCopyPolicy::MAX_ENTRIES).contains(&n))
    {
        return Err(DataError::Other(
            "host settings maxEntries must be between 1 and 1000000".into(),
        ));
    }
    Ok(())
}

/// Provenance is a scalar on the wire, including the invocation-only value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum PolicySource {
    Config(Layer),
    ThisLaunch,
}
impl fmt::Display for PolicySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Config(layer) => layer.as_str(),
            Self::ThisLaunch => "this_launch",
        })
    }
}
impl From<PolicySource> for String {
    fn from(source: PolicySource) -> Self {
        source.to_string()
    }
}
impl TryFrom<String> for PolicySource {
    type Error = String;
    fn try_from(source: String) -> Result<Self, Self::Error> {
        if source == "this_launch" {
            return Ok(Self::ThisLaunch);
        }
        serde_json::from_value(serde_json::Value::String(source))
            .map(Self::Config)
            .map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyValue<T> {
    pub value: T,
    pub source: PolicySource,
    pub key: String,
}

/// One immutable launch snapshot; limits apply separately to each seed root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCopyPolicy {
    agent: String,
    max_bytes: PolicyValue<u64>,
    max_entries: PolicyValue<u64>,
    exclude: PolicyValue<Vec<HostExcludePath>>,
}
impl HostCopyPolicy {
    pub const MIN_BYTES: u64 = 1024;
    pub const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
    pub const MIN_ENTRIES: u64 = 1;
    pub const MAX_ENTRIES: u64 = 1_000_000;

    pub fn builtin_default(agent: &str) -> Self {
        let default = |path| {
            super::fields::CONFIG_KEYS
                .iter()
                .find(|key| key.path == path)
                .expect("registered host copy key")
                .default_value()
        };
        Self {
            agent: agent.into(),
            max_bytes: PolicyValue {
                value: default("agents.hostSettings.maxBytes")
                    .as_str()
                    .expect("Size default")
                    .parse::<Size>()
                    .expect("valid default")
                    .bytes(),
                source: PolicySource::Config(Layer::Default),
                key: "agents.hostSettings.maxBytes".into(),
            },
            max_entries: PolicyValue {
                value: default("agents.hostSettings.maxEntries")
                    .as_u64()
                    .expect("entry default"),
                source: PolicySource::Config(Layer::Default),
                key: "agents.hostSettings.maxEntries".into(),
            },
            exclude: PolicyValue {
                value: serde_json::from_value(default("agents.hostSettings.overrides.*.exclude"))
                    .expect("valid registered exclusion default"),
                source: PolicySource::Config(Layer::Default),
                key: format!("agents.hostSettings.overrides.{agent}.exclude"),
            },
        }
    }

    pub fn resolve(
        config: &EffectiveConfig,
        agent: &str,
        roots: &[String],
    ) -> Result<Self, DataError> {
        let settings = config.host_settings();
        settings.validate()?;
        let specific = settings.overrides.as_ref().and_then(|map| map.get(agent));
        let mut result = Self::builtin_default(agent);
        let bytes = specific
            .and_then(|s| s.max_bytes.as_ref())
            .or(settings.max_bytes.as_ref());
        if let Some(bytes) = bytes {
            let key = if specific.is_some_and(|s| s.max_bytes.is_some()) {
                format!("agents.hostSettings.overrides.{agent}.maxBytes")
            } else {
                "agents.hostSettings.maxBytes".into()
            };
            result.max_bytes = PolicyValue {
                value: bytes.bytes(),
                source: PolicySource::Config(config.source_of(&key)),
                key,
            };
        }
        let entries = specific
            .and_then(|s| s.max_entries)
            .or(settings.max_entries);
        if let Some(entries) = entries {
            let key = if specific.is_some_and(|s| s.max_entries.is_some()) {
                format!("agents.hostSettings.overrides.{agent}.maxEntries")
            } else {
                "agents.hostSettings.maxEntries".into()
            };
            result.max_entries = PolicyValue {
                value: entries,
                source: PolicySource::Config(config.source_of(&key)),
                key,
            };
        }
        if let Some(exclude) = specific.and_then(|s| s.exclude.as_ref()) {
            result.exclude.value = HostExcludePath::parse_list(exclude)
                .map_err(|e| DataError::Other(e.to_string()))?;
            result.exclude.source = PolicySource::Config(config.source_of(&result.exclude.key));
        }
        result.validate_roots(roots)?;
        Ok(result)
    }

    fn validate_roots(&self, roots: &[String]) -> Result<(), DataError> {
        for path in &self.exclude.value {
            if !roots.iter().any(|root| path.is_within(Path::new(root))) {
                return Err(DataError::HostSettingsExclusion(
                    HostExcludeError::OutsideRoots {
                        entry: path.as_str().into(),
                        key: self.exclude.key.clone(),
                        source: self.exclude.source,
                        roots: roots.to_vec(),
                    },
                ));
            }
        }
        Ok(())
    }

    pub fn adjusted(
        &self,
        adjustment: &HostCopyAdjustment,
        roots: &[String],
    ) -> Result<Self, DataError> {
        validate_limits(adjustment.max_bytes, adjustment.max_entries)?;
        let mut result = self.clone();
        if let Some(bytes) = adjustment.max_bytes {
            result.max_bytes.value = bytes;
            result.max_bytes.source = PolicySource::ThisLaunch;
        }
        if let Some(entries) = adjustment.max_entries {
            result.max_entries.value = entries;
            result.max_entries.source = PolicySource::ThisLaunch;
        }
        if let Some(exclude) = &adjustment.exclude {
            result.exclude.value = HostExcludePath::parse_list(
                &exclude
                    .iter()
                    .map(|path| path.as_str().to_owned())
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| DataError::Other(e.to_string()))?;
            result.exclude.source = PolicySource::ThisLaunch;
        }
        result.validate_roots(roots)?;
        Ok(result)
    }

    /// Explicit engine/test policy; tiny budgets are useful at failure boundaries.
    pub fn with_limits(
        agent: &str,
        max_bytes: u64,
        max_entries: u64,
        exclude: Vec<HostExcludePath>,
    ) -> Self {
        let mut result = Self::builtin_default(agent);
        result.max_bytes.value = max_bytes;
        result.max_bytes.source = PolicySource::ThisLaunch;
        result.max_entries.value = max_entries;
        result.max_entries.source = PolicySource::ThisLaunch;
        result.exclude.value = exclude;
        result.exclude.source = PolicySource::ThisLaunch;
        result
    }
    pub fn agent(&self) -> &str {
        &self.agent
    }
    pub fn max_bytes(&self) -> &PolicyValue<u64> {
        &self.max_bytes
    }
    pub fn max_entries(&self) -> &PolicyValue<u64> {
        &self.max_entries
    }
    pub fn exclude(&self) -> &PolicyValue<Vec<HostExcludePath>> {
        &self.exclude
    }
    pub fn excludes(&self, path: &Path) -> bool {
        self.exclude.value.iter().any(|entry| entry.covers(path))
    }
    pub fn has_exclusion_below(&self, path: &Path) -> bool {
        self.exclude
            .value
            .iter()
            .any(|entry| entry.as_path() != path && entry.as_path().starts_with(path))
    }
    pub fn fingerprint(&self) -> String {
        let mut exclusions: Vec<_> = self
            .exclude
            .value
            .iter()
            .map(HostExcludePath::as_str)
            .collect();
        exclusions.sort_unstable();
        let bytes = serde_json::to_vec(&(
            self.agent(),
            self.max_bytes.value,
            self.max_entries.value,
            exclusions,
        ))
        .expect("policy serializes");
        crate::data::fs::hash::sha256_hex(&bytes)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCopyAdjustment {
    pub max_bytes: Option<u64>,
    pub max_entries: Option<u64>,
    /// Complete replacement, including inherited exclusions the user retained.
    pub exclude: Option<Vec<HostExcludePath>>,
}
impl HostCopyAdjustment {
    pub fn is_empty(&self) -> bool {
        self.max_bytes.is_none() && self.max_entries.is_none() && self.exclude.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCopySaveScope {
    Global,
    Repo,
    Project,
}
impl HostCopySaveScope {
    fn layer(self) -> Layer {
        match self {
            Self::Global => Layer::Global,
            Self::Repo => Layer::Repo,
            Self::Project => Layer::Project,
        }
    }
    fn kind(self) -> super::fields::FileKind {
        match self {
            Self::Global => super::fields::FileKind::Global,
            Self::Repo => super::fields::FileKind::Repo,
            Self::Project => super::fields::FileKind::Project,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCopyScopeOption {
    pub scope: HostCopySaveScope,
    pub path: PathBuf,
    pub masked_by: Vec<(String, Layer)>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCopySavePreview {
    pub scope: HostCopySaveScope,
    pub path: PathBuf,
    pub writes: Vec<(String, String)>,
    pub masked_by: Vec<(String, Layer)>,
}
#[derive(Debug, Clone)]
pub struct HostCopySavePlan {
    pub preview: HostCopySavePreview,
    // Presentation data must not be able to redirect the validated write.
    scope: HostCopySaveScope,
    path: PathBuf,
    baseline: Option<String>,
    file: super::file::ConfigFile,
    git_root: Option<PathBuf>,
    project: Option<(
        crate::data::project::ProjectStore,
        crate::data::project::ProjectId,
        crate::data::project::ProjectRevision,
    )>,
}

fn adjustment_writes(
    agent: &str,
    adjustment: &HostCopyAdjustment,
) -> Result<Vec<(String, String)>, DataError> {
    validate_limits(adjustment.max_bytes, adjustment.max_entries)?;
    let prefix = format!("agents.hostSettings.overrides.{agent}");
    let mut writes = vec![];
    if let Some(bytes) = adjustment.max_bytes {
        let size = Size::from_bytes_exact(bytes).ok_or_else(|| {
            DataError::Other(
                "saved sizes must be a whole number of KiB; round the byte limit up".into(),
            )
        })?;
        writes.push((format!("{prefix}.maxBytes"), size.as_str().to_owned()));
    }
    if let Some(entries) = adjustment.max_entries {
        writes.push((format!("{prefix}.maxEntries"), entries.to_string()));
    }
    if let Some(exclude) = &adjustment.exclude {
        let raw: Vec<_> = exclude.iter().map(|p| p.as_str().to_owned()).collect();
        HostExcludePath::parse_list(&raw).map_err(|e| DataError::Other(e.to_string()))?;
        writes.push((format!("{prefix}.exclude"), raw.join(",")));
    }
    if writes.is_empty() {
        return Err(DataError::Other(
            "choose a host-settings change before saving".into(),
        ));
    }
    for (key, value) in &writes {
        let resolved = super::fields::resolve(key).map_err(|e| DataError::Other(e.to_string()))?;
        super::fields::parse_input(resolved.key, value)
            .map_err(|e| DataError::Other(e.to_string()))?;
    }
    Ok(writes)
}

impl HostCopySavePlan {
    /// File targets and higher-precedence values for a proposed adjustment.
    pub fn scopes(
        config: &EffectiveConfig,
        git_root: Option<&Path>,
        agent: &str,
        adjustment: &HostCopyAdjustment,
    ) -> Result<Vec<HostCopyScopeOption>, DataError> {
        let writes = adjustment_writes(agent, adjustment)?;
        let mut options = vec![];
        let project = config.layers().project.as_ref();
        if let Some(root) = git_root.filter(|_| {
            !project.is_some_and(|p| p.setup_source == crate::data::project::SetupSource::Project)
        }) {
            options.push((HostCopySaveScope::Repo, super::file::repo_config_path(root)));
        }
        if let Some(project) = project {
            options.push((HostCopySaveScope::Project, project.path.clone()));
        }
        options.push((
            HostCopySaveScope::Global,
            super::file::global_config_path(config.env())?,
        ));
        Ok(options
            .into_iter()
            .map(|(scope, path)| HostCopyScopeOption {
                scope,
                path,
                masked_by: writes
                    .iter()
                    .filter_map(|(key, _)| {
                        let winner = config.source_of(key);
                        (winner > scope.layer()).then(|| (key.clone(), winner))
                    })
                    .collect(),
            })
            .collect())
    }

    /// Capture the validated contents and baseline behind the preview.
    pub fn prepare(
        config: &EffectiveConfig,
        git_root: Option<&Path>,
        agent: &str,
        adjustment: &HostCopyAdjustment,
        scope: HostCopySaveScope,
    ) -> Result<HostCopySavePlan, DataError> {
        let option = HostCopySavePlan::scopes(config, git_root, agent, adjustment)?
            .into_iter()
            .find(|option| option.scope == scope)
            .ok_or_else(|| {
                DataError::Other("that configuration scope is unavailable in this session".into())
            })?;
        let writes = adjustment_writes(agent, adjustment)?;
        let mut project_target = None;
        let mut baseline = None;
        let mut file = if scope == HostCopySaveScope::Project {
            let project = config.layers().project.as_ref().expect("scope checked");
            let store = crate::data::project::ProjectStore::from_env(config.env())?;
            let record = store.find(project.project_id)?;
            project_target = Some((store, project.project_id, record.revision.clone()));
            record.settings
        } else {
            if scope == HostCopySaveScope::Repo {
                crate::data::fs::config_file::refuse_symlinks_below(
                    git_root.expect("scope checked"),
                    &option.path,
                )?;
            }
            baseline = read_save_baseline(
                &option.path,
                if scope == HostCopySaveScope::Repo {
                    git_root
                } else {
                    None
                },
            )?;
            super::file::ConfigFile::parse(
                baseline.as_deref().unwrap_or("{}"),
                scope.kind(),
                &option.path,
            )?
        };
        let target = file
            .agents
            .get_or_insert_with(Default::default)
            .host_settings
            .get_or_insert_with(Default::default)
            .overrides
            .get_or_insert_with(Default::default)
            .entry(agent.into())
            .or_default();
        if let Some(bytes) = adjustment.max_bytes {
            target.max_bytes = Size::from_bytes_exact(bytes);
        }
        if let Some(entries) = adjustment.max_entries {
            target.max_entries = Some(entries);
        }
        if let Some(exclude) = &adjustment.exclude {
            target.exclude = Some(exclude.iter().map(|p| p.as_str().into()).collect());
        }
        let file = super::file::ConfigFile::from_value(file.to_value(), scope.kind())?;
        Ok(HostCopySavePlan {
            scope,
            path: option.path.clone(),
            preview: HostCopySavePreview {
                scope,
                path: option.path,
                writes,
                masked_by: option.masked_by,
            },
            baseline,
            file,
            git_root: git_root.map(Path::to_path_buf),
            project: project_target,
        })
    }
}

fn read_save_baseline(path: &Path, git_root: Option<&Path>) -> Result<Option<String>, DataError> {
    // One bounded no-follow read supplies both the parsed candidate and its
    // baseline. A change between two independent reads must not be lost.
    let root =
        crate::data::fs::path_guard::TrustedBase::resolve(path.parent().expect("config parent"));
    let read = match git_root {
        Some(root) => crate::data::fs::config_file::read_config_file_within(root, path),
        None => crate::data::fs::config_file::read_config_file_within(
            &root,
            &root.join(path.file_name().expect("config filename")),
        ),
    };
    match read {
        Err(DataError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        other => other,
    }
}

impl HostCopySavePlan {
    /// Commit only the write captured by this plan, after a fresh baseline check.
    pub fn apply(&self) -> Result<(), DataError> {
        if let Some((store, id, revision)) = &self.project {
            store.update_settings(*id, revision, &mut |document| {
                *document = self.file.to_value();
                Ok(())
            })?;
            return Ok(());
        }
        if self.scope == HostCopySaveScope::Repo {
            crate::data::fs::config_file::refuse_symlinks_below(
                self.git_root.as_deref().expect("planned repo"),
                &self.path,
            )?;
        }
        if read_save_baseline(
            &self.path,
            self.git_root
                .as_deref()
                .filter(|_| self.scope == HostCopySaveScope::Repo),
        )? != self.baseline
        {
            return Err(DataError::Other(format!(
                "{} changed while the copy settings were being chosen; nothing was saved",
                self.path.display()
            )));
        }
        self.file.save(&self.path, self.scope.kind())
    }
}

#[cfg(test)]
mod policy_tests {
    use super::super::{
        effective::{ConfigLayers, ProjectLayer},
        env::EnvSnapshot,
        fields::FileKind,
        file::ConfigFile,
        flags::FlagConfig,
        overrides::ConfigOverrides,
    };
    use super::*;
    use serde_json::json;
    fn file(value: serde_json::Value, kind: FileKind) -> ConfigFile {
        ConfigFile::from_value(value, kind).unwrap()
    }
    fn resolve(layers: ConfigLayers) -> HostCopyPolicy {
        let config = EffectiveConfig::resolve(
            layers,
            FlagConfig::default(),
            EnvSnapshot::with_overrides(Vec::<(String, String)>::new()),
        )
        .unwrap();
        HostCopyPolicy::resolve(
            &config,
            "future",
            &[".future".into(), ".config/future".into()],
        )
        .unwrap()
    }
    #[test]
    fn full_length_custom_agent_names_support_file_env_invocation_and_saved_policies() {
        let sandbox = awman_test_support::TestSandbox::new();
        let agent = "f".repeat(64);
        super::super::agent_definition::validate_agent_file_stem(&agent).unwrap();
        let key = format!("agents.hostSettings.overrides.{agent}.maxBytes");
        let global = file(
            json!({"agents":{"hostSettings":{"overrides":{
                agent.clone(): {"maxBytes":"2MiB", "exclude":[".future/cache"]}
            }}}}),
            FileKind::Global,
        );
        let env_key = super::super::fields::resolve(&key)
            .unwrap()
            .key
            .env_name(&[&agent]);
        let env = EnvSnapshot::with_overrides([
            ("HOME".to_string(), sandbox.home().display().to_string()),
            (
                "AWMAN_HOME".to_string(),
                sandbox.home().join("state").display().to_string(),
            ),
            (env_key, "4MiB".into()),
        ]);
        let layers = ConfigLayers {
            env: super::super::effective::env_overrides(&env, &[&global]).unwrap(),
            global,
            ..Default::default()
        };
        let config =
            EffectiveConfig::resolve(layers.clone(), FlagConfig::default(), env.clone()).unwrap();
        let policy = HostCopyPolicy::resolve(&config, &agent, &[".future".into()]).unwrap();
        assert_eq!(policy.max_bytes().value, 4 << 20);
        assert_eq!(policy.max_bytes().source, PolicySource::Config(Layer::Env));
        let config = EffectiveConfig::resolve(
            ConfigLayers {
                set: ConfigOverrides::parse_set_args(&[format!("{key}=8MiB")]).unwrap(),
                ..layers
            },
            FlagConfig::default(),
            env,
        )
        .unwrap();
        let policy = HostCopyPolicy::resolve(&config, &agent, &[".future".into()]).unwrap();
        assert_eq!(policy.max_bytes().value, 8 << 20);
        assert_eq!(policy.max_bytes().source, PolicySource::Config(Layer::Set));
        let plan = HostCopySavePlan::prepare(
            &config,
            None,
            &agent,
            &HostCopyAdjustment {
                max_bytes: Some(16 << 20),
                exclude: Some(vec![]),
                ..Default::default()
            },
            HostCopySaveScope::Global,
        )
        .unwrap();
        plan.apply().unwrap();
        let saved = ConfigFile::load(&plan.preview.path, FileKind::Global).unwrap();
        let entry = &saved
            .agents
            .unwrap()
            .host_settings
            .unwrap()
            .overrides
            .unwrap()[&agent];
        assert_eq!(entry.max_bytes.as_ref().unwrap().bytes(), 16 << 20);
        assert_eq!(entry.exclude, Some(vec![]));
        assert!(super::super::fields::resolve(&format!(
            "agents.hostSettings.overrides.{}.maxBytes",
            "f".repeat(65)
        ))
        .is_err());
        // Other maps keep their existing 63-character contract.
        assert!(super::super::fields::resolve(&format!("workServers.{agent}.url")).is_err());
    }

    #[test]
    fn catalogue_defaults_and_explicit_values_are_preserved() {
        let default = resolve(ConfigLayers::default());
        assert_eq!(default.max_bytes().value, 134_217_728);
        assert_eq!(default.max_entries().value, 5000);
        let explicit = resolve(ConfigLayers {
            global: file(
                json!({"agents":{"hostSettings":{"maxBytes":"32MiB","maxEntries":4}}}),
                FileKind::Global,
            ),
            ..Default::default()
        });
        assert_eq!(explicit.max_bytes().value, 32 * 1024 * 1024);
        assert_eq!(
            explicit.max_bytes().source,
            PolicySource::Config(Layer::Global)
        );
        assert_eq!(explicit.max_bytes().key, "agents.hostSettings.maxBytes");
        assert_eq!(explicit.max_entries().value, 4);
    }
    #[test]
    fn registered_map_merges_agents_and_leaves_but_replaces_arrays() {
        let global = file(
            json!({"agents":{"hostSettings":{"overrides":{"future":{"exclude":[".future/a"],"maxEntries":2},"other":{"maxBytes":"2MiB"}}}}}),
            FileKind::Global,
        );
        let repo = |exclude: Option<serde_json::Value>| {
            let mut block = json!({"maxBytes":"64MiB"});
            if let Some(exclude) = exclude {
                block["exclude"] = exclude;
            }
            file(
                json!({"agents":{"hostSettings":{"overrides":{"future":block}}}}),
                FileKind::Repo,
            )
        };
        for (value, expected, source) in [
            (None, vec![".future/a"], Layer::Global),
            (Some(json!([".future/b"])), vec![".future/b"], Layer::Repo),
            (Some(json!([])), vec![], Layer::Repo),
        ] {
            let config = EffectiveConfig::resolve(
                ConfigLayers {
                    global: global.clone(),
                    repo: repo(value),
                    ..Default::default()
                },
                FlagConfig::default(),
                EnvSnapshot::with_overrides(Vec::<(String, String)>::new()),
            )
            .unwrap();
            let policy = HostCopyPolicy::resolve(&config, "future", &[".future".into()]).unwrap();
            assert_eq!(policy.max_bytes().source, PolicySource::Config(Layer::Repo));
            assert_eq!(policy.max_entries().value, 2);
            assert_eq!(policy.exclude().source, PolicySource::Config(source));
            assert_eq!(
                policy
                    .exclude()
                    .value
                    .iter()
                    .map(HostExcludePath::as_str)
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(config
                .host_settings()
                .overrides
                .unwrap()
                .contains_key("other"));
        }
    }
    #[test]
    fn invocation_environment_and_project_owned_precedence_use_normal_resolver() {
        let config = |size| {
            file(
                json!({"agents":{"hostSettings":{"maxBytes":size}}}),
                FileKind::Global,
            )
        };
        let mut layers = ConfigLayers {
            global: config("2MiB"),
            repo: config("8MiB"),
            project: Some(ProjectLayer {
                file: config("4MiB"),
                path: "/private/project/config.json".into(),
                root: "/private/project".into(),
                project_id: crate::data::project::ProjectId::new(),
                revision: crate::data::project::ProjectRevision::of_bytes(b""),
                setup_source: crate::data::project::SetupSource::PrimaryRepo,
            }),
            ..Default::default()
        };
        assert_eq!(resolve(layers.clone()).max_bytes().value, 8 * 1024 * 1024);
        layers.project.as_mut().unwrap().setup_source = crate::data::project::SetupSource::Project;
        assert_eq!(resolve(layers.clone()).max_bytes().value, 4 * 1024 * 1024);
        layers.env =
            ConfigOverrides::parse_set_args(&["agents.hostSettings.maxBytes=16MiB".into()])
                .unwrap();
        assert_eq!(
            resolve(layers.clone()).max_bytes().source,
            PolicySource::Config(Layer::Env)
        );
        layers.set = ConfigOverrides::parse_set_args(&[
            "agents.hostSettings.maxBytes=32MiB".into(),
            "agents.hostSettings.overrides.future.exclude=".into(),
        ])
        .unwrap();
        let policy = resolve(layers);
        assert_eq!(policy.max_bytes().source, PolicySource::Config(Layer::Set));
        assert!(policy.exclude().value.is_empty());
        assert_eq!(policy.exclude().source, PolicySource::Config(Layer::Set));
        assert!(ConfigFile::from_value(
            json!({"agents":{"hostSettings":{"maxBytes":"1MiB"}}}),
            FileKind::Task
        )
        .is_err());
    }
    #[test]
    fn ranges_root_membership_adjustments_and_fingerprint_are_shared() {
        for arg in [
            "agents.hostSettings.maxBytes=0KiB",
            "agents.hostSettings.maxBytes=65GiB",
            "agents.hostSettings.maxEntries=0",
            "agents.hostSettings.maxEntries=1000001",
            "agents.hostSettings.overrides.future.exclude=.future/a,.future/a/b",
        ] {
            assert!(
                ConfigOverrides::parse_set_args(&[arg.into()]).is_err(),
                "{arg}"
            );
        }
        let base = HostCopyPolicy::builtin_default("future");
        let adjustment = HostCopyAdjustment {
            max_bytes: Some(2 * 1024 * 1024),
            exclude: Some(vec![
                HostExcludePath::parse(".config/future/plugins").unwrap()
            ]),
            ..Default::default()
        };
        assert!(base.adjusted(&adjustment, &[".future".into()]).is_err());
        let adjusted = base
            .adjusted(&adjustment, &[".config/future".into()])
            .unwrap();
        assert_eq!(adjusted.max_bytes().source, PolicySource::ThisLaunch);
        assert!(adjusted.excludes(Path::new(".config/future/plugins/cache")));
        assert!(!adjusted.excludes(Path::new(".config/future/plugins-extra")));
        assert!(adjusted.has_exclusion_below(Path::new(".config/future")));
        assert_ne!(base.fingerprint(), adjusted.fingerprint());
        let mut other_source = adjusted.clone();
        other_source.max_bytes.source = PolicySource::Config(Layer::Repo);
        assert_eq!(adjusted.fingerprint(), other_source.fingerprint());
        assert_eq!(
            serde_json::from_str::<HostCopyPolicy>(&serde_json::to_string(&adjusted).unwrap())
                .unwrap(),
            adjusted
        );
    }
    #[test]
    fn save_plans_preserve_unrelated_edits_and_refuse_stale_previews() {
        let sandbox = awman_test_support::TestSandbox::new();
        let env = EnvSnapshot::with_overrides([
            ("HOME", sandbox.home().display().to_string()),
            (
                "AWMAN_HOME",
                sandbox.home().join("state").display().to_string(),
            ),
        ]);
        let path = super::super::file::global_config_path(&env).unwrap();
        file(json!({"agents":{"default":"codex"}}), FileKind::Global)
            .save(&path, FileKind::Global)
            .unwrap();
        let config =
            EffectiveConfig::resolve(ConfigLayers::default(), FlagConfig::default(), env).unwrap();
        let adjustment = HostCopyAdjustment {
            max_bytes: Some(256 * 1024 * 1024),
            exclude: Some(vec![]),
            ..Default::default()
        };
        let mut plan = HostCopySavePlan::prepare(
            &config,
            Some(&sandbox.work()),
            "future",
            &adjustment,
            HostCopySaveScope::Global,
        )
        .unwrap();
        let scopes =
            HostCopySavePlan::scopes(&config, Some(&sandbox.work()), "future", &adjustment)
                .unwrap();
        assert_eq!(scopes[0].scope, HostCopySaveScope::Repo);
        let redirected = sandbox.work().join("unreviewed.json");
        plan.preview.path = redirected.clone();
        plan.preview.scope = HostCopySaveScope::Repo;
        plan.apply().unwrap();
        assert!(!redirected.exists());
        let saved = ConfigFile::load(&path, FileKind::Global).unwrap();
        assert_eq!(
            saved.agents.as_ref().unwrap().default.as_deref(),
            Some("codex")
        );
        assert_eq!(
            saved
                .agents
                .unwrap()
                .host_settings
                .unwrap()
                .overrides
                .unwrap()["future"]
                .max_bytes
                .as_ref()
                .unwrap()
                .as_str(),
            "256MiB"
        );
        let plan = HostCopySavePlan::prepare(
            &config,
            None,
            "future",
            &adjustment,
            HostCopySaveScope::Global,
        )
        .unwrap();
        let external = file(json!({"agents":{"default":"claude"}}), FileKind::Global);
        external.save(&path, FileKind::Global).unwrap();
        assert!(plan.apply().is_err());
        assert_eq!(ConfigFile::load(&path, FileKind::Global).unwrap(), external);
    }
}
