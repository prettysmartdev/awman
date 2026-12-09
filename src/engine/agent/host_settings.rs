//! Host configuration is a selected input, never a copy of an agent's live
//! state directory. Provider layouts belong to the first-party table.
use std::path::Path;

use super::{session_seed, AgentDefinition};
use crate::data::fs::path_guard::TrustedBase;
use crate::engine::error::EngineError;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostSettingsSpec {
    pub trust: Option<WorkspaceTrustSpec>,
    /// HOME-relative files or complete configuration subtrees.
    pub paths: Vec<String>,
    /// Filename suffixes within an exact directory (Codex config profiles).
    pub file_suffixes: Vec<(String, String)>,
    /// Sensitive filenames excluded at every depth, case-insensitively.
    pub excluded_names: Vec<String>,
    /// Additional native skill discovery roots replaced in named projects.
    pub skill_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTrustSpec {
    pub file: String,
    pub format: WorkspaceTrustFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTrustFormat {
    CodexToml,
    ClaudeJson,
    JsonArray(String),
}

impl HostSettingsSpec {
    fn includes(&self, path: &Path) -> bool {
        if path.components().any(|part| {
            self.excluded_names.iter().any(|name| {
                part.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(name)
            })
        }) {
            return false;
        }
        self.paths.iter().any(|selected| {
            let selected = Path::new(selected);
            selected.starts_with(path) || path.starts_with(selected)
        }) || self.file_suffixes.iter().any(|(directory, suffix)| {
            path.parent() == Some(Path::new(directory))
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(suffix))
        })
    }
}

/// Shared by ordinary overlays and private session storage. Selection happens
/// before any entry is opened; accepted inputs retain all secure copy checks.
/// Returns whether `~/<relative>` existed.
pub(crate) fn seed(
    definition: &AgentDefinition,
    home: Option<&TrustedBase>,
    data_home: Option<&Path>,
    relative: &str,
    destination: &Path,
    project: bool,
) -> Result<bool, EngineError> {
    session_seed::seed_selected(home, data_home, relative, destination, &|path| {
        selected(definition, relative, project, path)
    })
    .map_err(|error| named(definition, relative, error))
}

/// Whether [`seed`] would copy any entry of `~/<relative>`, without staging
/// anything.
pub(crate) fn selects_any(
    definition: &AgentDefinition,
    home: Option<&TrustedBase>,
    data_home: Option<&Path>,
    relative: &str,
    project: bool,
) -> Result<bool, EngineError> {
    session_seed::any_selected(home, data_home, relative, &|path| {
        selected(definition, relative, project, path)
    })
    .map_err(|error| named(definition, relative, error))
}

/// Whether `path` (relative to `~/<relative>`) is a selected input. A named
/// project replaces native skill directories with its own selected skills.
fn selected(definition: &AgentDefinition, relative: &str, project: bool, path: &Path) -> bool {
    let path = Path::new(relative).join(path);
    if project
        && (definition
            .skills_mount
            .as_deref()
            .is_some_and(|skills| path.starts_with(skills))
            || definition.host_settings.as_ref().is_some_and(|spec| {
                spec.skill_paths
                    .iter()
                    .any(|skills| path.starts_with(skills))
            }))
    {
        return false;
    }
    definition
        .host_settings
        .as_ref()
        .is_none_or(|spec| spec.includes(&path))
}

fn named(definition: &AgentDefinition, relative: &str, error: EngineError) -> EngineError {
    EngineError::HostSettings {
        agent: definition.name.to_string(),
        relative: relative.to_string(),
        source: Box::new(error),
    }
}
