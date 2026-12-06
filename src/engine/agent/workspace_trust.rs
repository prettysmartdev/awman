//! Seed native folder trust only in execution-private configuration.
use super::host_settings::{WorkspaceTrustFormat, WorkspaceTrustSpec};
use crate::engine::{container::options::OverlaySpec, error::EngineError};
use std::path::{Path, PathBuf};

pub(super) fn stage(
    spec: &WorkspaceTrustSpec,
    home: &Path,
    paths: &[PathBuf],
    overlays: &[OverlaySpec],
    private_roots: &[PathBuf],
) -> Result<(), EngineError> {
    let guest = home.join(&spec.file);
    // A lease canonicalizes every final mount source, so compare resolved
    // spellings: on Windows the canonical form of a private root is a
    // verbatim `\\?\` path its lexical spelling never prefixes.
    let resolve = crate::data::fs::path_guard::canonicalize_lenient;
    let private_roots: Vec<PathBuf> = private_roots.iter().map(|root| resolve(root)).collect();
    let mount = overlays
        .iter()
        .filter(|mount| {
            guest.starts_with(&mount.container_path) && {
                let host = resolve(&mount.host_path);
                private_roots.iter().any(|root| host.starts_with(root))
            }
        })
        .max_by_key(|mount| mount.container_path.components().count())
        .ok_or_else(|| {
            EngineError::Config(format!(
                "workspace trust has no private settings directory: {}",
                spec.file
            ))
        })?;
    let relative = guest
        .strip_prefix(&mount.container_path)
        .expect("contained");
    if relative.as_os_str().is_empty()
        || mount.permission != crate::data::config::overlays::OverlayPermission::ReadWrite
        || !mount.host_path.is_dir()
    {
        return Err(EngineError::Config(
            "workspace trust requires a writable directory, not a file mount".into(),
        ));
    }
    let file = mount.host_path.join(relative);
    let source = crate::data::fs::config_file::read_config_file_within(&mount.host_path, &file)?
        .unwrap_or_default();
    let bad =
        |error: String| EngineError::Config(format!("private settings {}: {error}", spec.file));
    let content = match &spec.format {
        WorkspaceTrustFormat::CodexToml => {
            let mut value = source
                .parse::<toml::Table>()
                .map_err(|e| bad(e.to_string()))?;
            let projects = value
                .entry("projects")
                .or_insert(toml::Value::Table(Default::default()))
                .as_table_mut()
                .ok_or_else(|| bad("projects must be a table".into()))?;
            for (_, project) in projects.iter_mut() {
                if let Some(project) = project.as_table_mut() {
                    project.remove("trust_level");
                }
            }
            projects.retain(|_, project| !project.as_table().is_some_and(|table| table.is_empty()));
            for path in paths {
                let project = projects
                    .entry(path.to_string_lossy().into_owned())
                    .or_insert(toml::Value::Table(Default::default()))
                    .as_table_mut()
                    .ok_or_else(|| bad("project must be a table".into()))?;
                project.insert("trust_level".into(), toml::Value::String("trusted".into()));
            }
            toml::to_string(&value).map_err(|e| bad(e.to_string()))?
        }
        WorkspaceTrustFormat::ClaudeJson => edit_json(&source, &bad, |object| {
            let projects = object
                .entry("projects")
                .or_insert(serde_json::json!({}))
                .as_object_mut()
                .ok_or_else(|| bad("projects must be an object".into()))?;
            for project in projects.values_mut() {
                if let Some(project) = project.as_object_mut() {
                    project.remove("hasTrustDialogAccepted");
                }
            }
            projects
                .retain(|_, project| !project.as_object().is_some_and(|object| object.is_empty()));
            for path in paths {
                let project = projects
                    .entry(path.to_string_lossy().into_owned())
                    .or_insert(serde_json::json!({}))
                    .as_object_mut()
                    .ok_or_else(|| bad("project must be an object".into()))?;
                project.insert("hasTrustDialogAccepted".into(), true.into());
            }
            Ok(())
        })?,
        WorkspaceTrustFormat::JsonArray(key) => edit_json(&source, &bad, |object| {
            object.insert(
                key.clone(),
                serde_json::Value::Array(
                    paths
                        .iter()
                        .map(|path| path.to_string_lossy().into_owned().into())
                        .collect(),
                ),
            );
            Ok(())
        })?,
    };
    // Profile runs may contain files written by a previous guest. Keep both
    // reads and atomic replacements anchored beneath the private root.
    crate::data::fs::config_file::write_config_file_within(&mount.host_path, &file, &content)?;
    Ok(())
}

/// Apply `edit` to the JSON object in `source` (an empty file is `{}`) and
/// render the result.
fn edit_json(
    source: &str,
    bad: &dyn Fn(String) -> EngineError,
    edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>) -> Result<(), EngineError>,
) -> Result<String, EngineError> {
    let mut value = if source.is_empty() {
        serde_json::json!({})
    } else {
        crate::data::jsonc::parse_tolerant(source).map_err(|e| bad(e.to_string()))?
    };
    let object = value
        .as_object_mut()
        .ok_or_else(|| bad("settings must be an object".into()))?;
    edit(object)?;
    serde_json::to_string_pretty(&value).map_err(|e| bad(e.to_string()))
}
