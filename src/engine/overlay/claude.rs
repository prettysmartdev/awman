//! Claude's settings tree: what may be copied and what must be stripped.
//!
//! Split out of `engine/overlay/mod.rs` by WI 0114 F-51. A child module of
//! `overlay`, so it reaches `OverlayEngine`'s private items unchanged.

use super::*;

/// Claude's global config (`~/.claude.json`) as delivered into the private
/// settings copy, or `{}` when the host has none. `oauthAccount` is removed,
/// and so are the host `projects` entries: they are keyed by host paths no
/// container path matches, carry host history and grow without bound. Folder
/// trust for the launch's directories is added later, by workspace trust.
pub(crate) fn claude_config(
    home: &crate::data::fs::path_guard::TrustedBase,
) -> Result<serde_json::Value, EngineError> {
    let path = home.join(".claude.json");
    let Some(raw) = crate::data::fs::skill_dirs::read_host_file(home, ".claude.json")? else {
        return Ok(serde_json::json!({}));
    };
    // Decode lossily: a stray non-UTF-8 byte must not turn into an error that
    // tempts a caller into mounting the unsanitized host file.
    let raw = String::from_utf8_lossy(&raw);
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| EngineError::io(&path, std::io::Error::other(e)))?;
    let Some(object) = value.as_object_mut() else {
        return Err(EngineError::io(
            &path,
            std::io::Error::other("Claude config must be a JSON object"),
        ));
    };
    object.remove("oauthAccount");
    object.remove("projects");
    Ok(value)
}

/// Patch only the already validated, private settings copy.
pub(crate) fn configure_claude_settings(tmp_root: &Path, yolo: bool) -> Result<(), std::io::Error> {
    // Inject (or update) settings.json to suppress LSP banner and optionally
    // grant yolo bypass-permissions.
    let settings_path = tmp_root.join("settings.json");
    // The anchored config reader keeps a separate 4 MiB parsing bound.
    // Raising a streaming copy budget must not raise this allocation limit.
    let mut settings: serde_json::Value = match crate::data::fs::config_file::read_config_file_within(tmp_root, &settings_path)
        .map_err(|e| std::io::Error::other(format!("settings.json transformation requires a stable regular config of at most 4 MiB (independent of the copy budget): {e}")))? {
        Some(text) => serde_json::from_str(&text).map_err(std::io::Error::other)?,
        None => serde_json::json!({}),
    };
    if !settings.is_object() {
        return Err(std::io::Error::other(
            "Claude settings must be a JSON object",
        ));
    }
    if let serde_json::Value::Object(obj) = &mut settings {
        // Set both LSP suppression keys for compatibility with different
        // Claude Code versions.
        obj.insert(
            "hasShownLspRecommendation".into(),
            serde_json::Value::Bool(true),
        );
        obj.insert(
            "lspRecommendationDismissed".into(),
            serde_json::Value::Bool(true),
        );
        if yolo {
            obj.insert(
                "skipDangerousModePermissionPrompt".into(),
                serde_json::Value::Bool(true),
            );
            obj.insert(
                "permissionMode".into(),
                serde_json::Value::String("bypassPermissions".into()),
            );
        }
    }
    crate::data::fs::private_files::write_private_json_atomic(&settings_path, &settings, || Ok(()))
        .map_err(std::io::Error::other)?;
    Ok(())
}
