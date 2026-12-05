//! Host configuration is a selected input, never a copy of an agent's live
//! state directory. Provider layouts belong to the first-party table.
use std::path::Path;

use super::{session_seed, AgentDefinition};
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
pub(crate) fn seed(
    definition: &AgentDefinition,
    home: Option<&Path>,
    data_home: Option<&Path>,
    relative: &str,
    destination: &Path,
    project: bool,
) -> Result<(), EngineError> {
    let root = Path::new(relative);
    session_seed::seed_selected_with_data_home(
        home,
        data_home,
        relative,
        destination,
        session_seed::SEED_MAX_ENTRIES,
        session_seed::SEED_MAX_BYTES,
        &|path| {
            let path = root.join(path);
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
        },
    )
    .map_err(|error| {
        EngineError::Config(format!(
            "{} host settings (~/{relative}): {error}",
            definition.name
        ))
    })
}
