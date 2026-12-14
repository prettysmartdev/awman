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
    destination: Option<&Path>,
    project: bool,
) -> Result<bool, EngineError> {
    if definition
        .host_settings
        .as_ref()
        .is_some_and(|spec| spec.paths.is_empty() && spec.file_suffixes.is_empty())
    {
        return Ok(false);
    }
    session_seed::seed_selected(home, data_home, relative, destination, &|path| {
        selection(definition, relative, project, path)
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
    if definition
        .host_settings
        .as_ref()
        .is_some_and(|spec| spec.paths.is_empty() && spec.file_suffixes.is_empty())
    {
        return Ok(false);
    }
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
        && (definition.skills_mount.as_deref().is_some_and(|skills| {
            let skills = Path::new(skills);
            skills != Path::new(relative)
                && skills.starts_with(relative)
                && path.starts_with(skills)
        }) || definition.host_settings.as_ref().is_some_and(|spec| {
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

fn selection(
    definition: &AgentDefinition,
    relative: &str,
    project: bool,
    path: &Path,
) -> session_seed::Selection {
    if !selected(definition, relative, project, path) {
        return session_seed::Selection::Skip;
    }
    let full = Path::new(relative).join(path);
    if definition.host_settings.as_ref().is_some_and(|spec| {
        !spec.paths.iter().any(|selected| full.starts_with(selected))
            && !spec.file_suffixes.iter().any(|(dir, suffix)| {
                full.parent() == Some(Path::new(dir))
                    && full
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(suffix))
            })
    }) {
        session_seed::Selection::Directory
    } else {
        session_seed::Selection::Include
    }
}

fn named(definition: &AgentDefinition, relative: &str, error: EngineError) -> EngineError {
    let error = if matches!(
        definition.origin,
        super::definition::AgentOrigin::Custom { .. }
    ) && definition.host_settings.is_none()
        && (matches!(&error, EngineError::Config(message) if message.contains("partial copy"))
            || is_refused_entry(&error))
    {
        EngineError::Config(format!(
            "{error}; or list only the files the agent needs in settings.host_paths"
        ))
    } else {
        error
    };
    EngineError::HostSettings {
        agent: definition.name.to_string(),
        relative: relative.to_string(),
        source: Box::new(error),
    }
}

fn is_refused_entry(error: &EngineError) -> bool {
    #[cfg(unix)]
    {
        matches!(error, EngineError::HostEntryRefused { .. })
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    fn definition() -> AgentDefinition {
        let mut def = crate::engine::agent::first_party::first_party("codex").unwrap();
        def.settings_mount = super::super::SettingsMount::Direct(".pi/agent".into());
        def.host_settings = None;
        def
    }

    #[test]
    fn settings_are_kept_for_equal_and_ancestor_skill_destinations() {
        let mut def = definition();
        for skills in [".pi/agent", ".pi", ".pi/agent/skills", ".other"] {
            def.skills_mount = Some(skills.into());
            assert!(
                selected(&def, ".pi/agent", true, Path::new("settings.json")),
                "{skills}"
            );
            assert!(selected(
                &def,
                ".pi/agent",
                false,
                Path::new("skills/guide/SKILL.md")
            ));
            assert_eq!(
                selected(&def, ".pi/agent", true, Path::new("skills/guide/SKILL.md")),
                skills != ".pi/agent/skills"
            );
        }
    }

    #[test]
    fn approved_selection_includes_ancestors_and_subtrees_and_keeps_skill_isolation() {
        let mut def = definition();
        def.skills_mount = Some(".pi/agent/skills".into());
        def.host_settings = Some(HostSettingsSpec {
            paths: vec![
                ".pi/agent/extensions/nested/config.json".into(),
                ".pi/agent/skills".into(),
            ],
            ..Default::default()
        });
        for path in [
            "extensions",
            "extensions/nested",
            "extensions/nested/config.json",
        ] {
            assert!(selected(&def, ".pi/agent", true, Path::new(path)), "{path}");
        }
        for path in [
            "settings.json",
            "extensions/other",
            "skills",
            "skills/guide/SKILL.md",
        ] {
            assert!(
                !selected(&def, ".pi/agent", true, Path::new(path)),
                "{path}"
            );
        }
        def.host_settings = Some(HostSettingsSpec::default());
        for path in ["", "settings.json", "extensions/config.json"] {
            assert!(!selected(&def, ".pi/agent", false, Path::new(path)));
        }
    }

    #[test]
    fn first_party_skill_destinations_never_equal_or_contain_settings() {
        for name in crate::data::config::agent_definition::FIRST_PARTY_AGENT_NAMES {
            let def = crate::engine::agent::first_party::first_party(name).unwrap();
            crate::engine::overlay::OverlayEngine::check_skill_delivery(
                &def,
                &crate::data::session::AgentName::new(*name).unwrap(),
                &crate::engine::overlay::SkillDeliveryCheck {
                    names: &[],
                    project: true,
                    delivers_files: true,
                    bulk_requested: false,
                },
            )
            .unwrap();
        }
    }
}
