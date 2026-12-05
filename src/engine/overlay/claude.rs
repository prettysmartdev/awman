//! Claude's settings tree: what may be copied, what must be stripped, and
//! what a synthesised minimal tree looks like.
//!
//! Split out of `engine/overlay/mod.rs` by WI 0114 F-51. A child module of
//! `overlay`, so it reaches `OverlayEngine`'s private items unchanged.

use super::*;
/// Strip `oauthAccount` from `~/.claude.json`, inject
/// `projects["/workspace"]["hasTrustDialogAccepted"] = true` to suppress the
/// in-container trust dialog, and write the result to a `TempDir` whose
/// lifetime is owned by the caller. The sanitized path is `<tempdir>/claude.json`.
pub(crate) fn sanitize_claude_config(
    src: &Path,
) -> Result<(tempfile::TempDir, PathBuf), std::io::Error> {
    // Decode lossily: a stray non-UTF-8 byte must not turn into an error that
    // tempts a caller into mounting the unsanitized host file.
    let raw = crate::data::fs::skill_dirs::read_skill_file(
        src.parent()
            .ok_or_else(|| std::io::Error::other("config has no parent"))?,
        src.file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| std::io::Error::other("invalid config filename"))?,
    )
    .map_err(std::io::Error::other)?;
    let raw = String::from_utf8_lossy(&raw);
    let mut value: serde_json::Value = serde_json::from_str(&raw).map_err(std::io::Error::other)?;
    if !value.is_object() {
        return Err(std::io::Error::other("Claude config must be a JSON object"));
    }
    if let serde_json::Value::Object(obj) = &mut value {
        obj.remove("oauthAccount");
        // Host `projects` entries are keyed by host paths no container path
        // matches; they carry host history and grow without bound. Start from
        // the same trusted `/workspace` entry as profile seeding; workspace
        // trust then adds the launch's actual directories.
        obj.insert(
            "projects".into(),
            serde_json::json!({"/workspace": {"hasTrustDialogAccepted": true}}),
        );
    }

    let tmp_dir = tempfile::Builder::new().prefix("awman-claude-").tempdir()?;
    let dest = tmp_dir.path().join("claude.json");
    crate::data::fs::private_files::write_private_json_atomic(&dest, &value, || Ok(()))
        .map_err(std::io::Error::other)?;
    Ok((tmp_dir, dest))
}

/// Patch only the already validated, private settings copy.
pub(crate) fn configure_claude_settings(tmp_root: &Path, yolo: bool) -> Result<(), std::io::Error> {
    // Inject (or update) settings.json to suppress LSP banner and optionally
    // grant yolo bypass-permissions.
    let settings_path = tmp_root.join("settings.json");
    let mut settings: serde_json::Value = if settings_path.exists() {
        serde_json::from_slice(&std::fs::read(&settings_path)?).map_err(std::io::Error::other)?
    } else {
        serde_json::json!({})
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

/// Synthesize a minimal `.claude.json` for first-time users: trust dialog
/// accepted for `/workspace`, no oauthAccount.
pub(crate) fn synthesize_minimal_claude_config(
) -> Result<(tempfile::TempDir, PathBuf), std::io::Error> {
    let value = serde_json::json!({
        "projects": {
            "/workspace": {
                "hasTrustDialogAccepted": true
            }
        }
    });
    let tmp_dir = tempfile::Builder::new()
        .prefix("awman-claude-minimal-")
        .tempdir()?;
    let dest = tmp_dir.path().join("claude.json");
    crate::data::fs::private_files::write_private_json_atomic(&dest, &value, || Ok(()))
        .map_err(std::io::Error::other)?;
    Ok((tmp_dir, dest))
}
