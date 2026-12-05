//! Staging an agent's own settings directory into a container.
//!
//! Split out of `engine/overlay/mod.rs` by WI 0114 F-51. A child module of
//! `overlay`, so it reaches `OverlayEngine`'s private items unchanged.

use super::*;

impl OverlayEngine {
    /// Per-agent private settings overlays. Missing host settings start empty;
    /// agents with no settings delivery return an empty list.
    pub fn agent_settings_overlays(
        &self,
        agent: &AgentName,
        git_root: &Path,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        self.agent_settings_overlays_with(agent, false, git_root, None)
    }

    /// Like `agent_settings_overlays` but threading the `yolo` flag so the
    /// Claude agent path can inject the bypass-permissions setting, and an
    /// optional `container_home_override` so all overlay container paths
    /// agree on the agent's home directory (matches `resolve_user_overlay`
    /// and `skill_overlays`).
    pub fn agent_settings_overlays_with(
        &self,
        agent: &AgentName,
        yolo: bool,
        git_root: &Path,
        container_home_override: Option<&str>,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        let definition = resolve_definition(&self.snapshot(), agent, git_root);
        self.agent_settings_overlays_with_credentials(
            agent,
            definition.as_deref(),
            yolo,
            git_root,
            container_home_override,
            false,
            false,
            crate::data::fs::data_paths::data_home(&self.snapshot())
                .ok()
                .as_deref(),
        )
        .map(|(overlays, _)| overlays)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn agent_settings_overlays_with_credentials(
        &self,
        agent: &AgentName,
        definition: Option<&AgentDefinition>,
        yolo: bool,
        git_root: &Path,
        container_home_override: Option<&str>,
        materialize_credentials: bool,
        project: bool,
        data_home: Option<&Path>,
    ) -> Result<(Vec<OverlaySpec>, Vec<StagedCredentialFile>), EngineError> {
        let home = self.auth_resolver.home();
        let mut out = Vec::new();
        let mut staged_credentials = Vec::new();
        let container_home = container_home_override
            .map(|s| s.to_string())
            .or_else(|| detect_container_home(home, agent.as_str(), git_root))
            .unwrap_or_else(|| "/root".to_string());

        let Some(definition) = definition else {
            return Ok((out, staged_credentials));
        };
        // Commit ownership only after every settings/credential operation
        // succeeds. A refused input must not accumulate copies in a daemon.
        let mut pending = Vec::new();
        let mut retain = |dir: tempfile::TempDir| {
            let path = dir.path().to_path_buf();
            pending.push(dir);
            path
        };
        // A failed private copy is never replaced with a live host mount.
        let stage = |relative: &str| -> Result<tempfile::TempDir, EngineError> {
            // The snapshot's temporary directory is a trusted base: already
            // canonical, so anchored no-follow access to the copy succeeds.
            let parent = self.snapshot().temp_dir();
            let tmp = tempfile::Builder::new()
                .prefix("awman-agent-settings-")
                .tempdir_in(&parent)
                .map_err(|e| EngineError::io(&parent, e))?;
            crate::engine::agent::host_settings::seed(
                definition,
                Some(home),
                data_home,
                relative,
                tmp.path(),
                project,
            )?;
            Ok(tmp)
        };
        match &definition.settings_mount {
            SettingsMount::Claude => {
                let cfg = home.join(".claude.json");
                let staged = match std::fs::symlink_metadata(&cfg) {
                    Ok(_) => sanitize_claude_config(&cfg),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        synthesize_minimal_claude_config()
                    }
                    Err(e) => Err(e),
                }
                .map_err(|e| EngineError::io(&cfg, e))?;
                let (tmp, host_path) = staged;
                let settings = stage(".claude")?;
                std::fs::copy(&host_path, settings.path().join(".claude.json"))
                    .map_err(|e| EngineError::io(&host_path, e))?;
                drop(tmp);
                configure_claude_settings(settings.path(), yolo)
                    .map_err(|e| EngineError::io(home.join(".claude/settings.json"), e))?;
                self.plant_credential_file(
                    agent,
                    settings.path(),
                    materialize_credentials,
                    &mut staged_credentials,
                )?;
                out.push(OverlaySpec {
                    host_path: retain(settings),
                    container_path: Path::new(&container_home).join(".claude"),
                    permission: OverlayPermission::ReadWrite,
                });
            }
            SettingsMount::Direct(root) => {
                for relative in std::iter::once(root).chain(&definition.extra_settings_mounts) {
                    let tmp = stage(relative)?;
                    // An optional settings source that does not exist must
                    // not introduce a mount (notably in sealed queued jobs).
                    if relative != root && !host_settings_exist(&home.join(relative))? {
                        continue;
                    }
                    out.push(OverlaySpec {
                        host_path: retain(tmp),
                        container_path: Path::new(&container_home).join(relative),
                        permission: OverlayPermission::ReadWrite,
                    });
                }
            }
            SettingsMount::Antigravity => {
                let tmp = stage(".gemini")?;
                let secrets = (self.secret_files_provider)(agent);
                for secret in secrets {
                    write_secret_file(tmp.path(), &secret)
                        .map_err(|e| EngineError::io(tmp.path(), e))?;
                }
                out.push(OverlaySpec {
                    host_path: retain(tmp),
                    container_path: Path::new(&container_home).join(".gemini"),
                    permission: OverlayPermission::ReadWrite,
                });
            }
            SettingsMount::None => {}
        }

        self.sanitized
            .lock()
            .map_err(|_| EngineError::Config("settings staging lock unavailable".into()))?
            .extend(pending);
        Ok((out, staged_credentials))
    }

    pub(crate) fn plant_credential_file(
        &self,
        agent: &AgentName,
        staged_root: &Path,
        materialize_credentials: bool,
        staged: &mut Vec<StagedCredentialFile>,
    ) -> Result<(), EngineError> {
        if !materialize_credentials {
            return Ok(());
        }
        let Some(file) = (self.credential_provider)(agent) else {
            return Ok(());
        };
        write_credential_file_atomic(staged_root, &file)
            .map_err(|error| EngineError::io(staged_root, error))?;
        // The descriptor's materialized Claude JSON has the same deliberately
        // refresh-token-free shape as the source parser accepts. Parse only the
        // access token/expiry fields to create the monitor's opaque identity.
        let fingerprint = credential_fingerprint_for_file(&file)?;
        staged.push(StagedCredentialFile {
            agent: agent.clone(),
            path: staged_root.join(&file.relative_path),
            root: staged_root.to_path_buf(),
            fingerprint,
        });
        Ok(())
    }
}

fn host_settings_exist(path: &Path) -> Result<bool, EngineError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(EngineError::io(path, error)),
    }
}

/// Whether canonical `dir` contains, or is inside, a directory a settings
/// mount must never expose: awman's real data home (wherever XDG or
/// `AWMAN_HOME` put it — it holds the trust store and global
/// definitions) and the real target of every deny-listed HOME directory, so
/// a relocated `~/.awman -> ~/state` is protected under its alias too. A
/// root that does not exist yet is compared through its nearest existing
/// ancestor, so mounting a parent cannot let an agent create it. ASCII case
/// is folded, as for the deny list.
///
/// When the data home *is* HOME (an `AWMAN_HOME=$HOME` setup), every
/// settings directory is inside it, so only its awman-owned children
/// (`agents/`, `squad/`) are protected in both directions; HOME itself, which
/// holds the trust store, is never mountable anyway.
pub(crate) fn overlaps_protected_root(dir: &Path, home: &Path, data_home: Option<&Path>) -> bool {
    use crate::data::config::agent_definition::HOST_DIR_DENY_LIST;
    use crate::data::fs::agent_dirs::AGENTS_SUBDIR;
    let fold = |p: &Path| PathBuf::from(p.to_string_lossy().to_ascii_lowercase());
    let canonical = |p: &Path| {
        let resolved = crate::data::fs::path_guard::canonicalize_lenient(p);
        resolved.is_absolute().then(|| fold(&resolved))
    };
    let Some(dir) = canonical(dir) else {
        return true;
    };
    let overlaps = |root: &PathBuf| dir.starts_with(root) || root.starts_with(&dir);
    let mut both_ways: Vec<PathBuf> = HOST_DIR_DENY_LIST
        .iter()
        .filter_map(|denied| canonical(&home.join(denied)))
        .collect();
    if let Some(data_home) = data_home.and_then(canonical) {
        // Never mount the data home or anything above it.
        if data_home.starts_with(&dir) {
            return true;
        }
        if Some(&data_home) == canonical(home).as_ref() {
            both_ways.extend(
                [AGENTS_SUBDIR, "squad"]
                    .iter()
                    .map(|child| data_home.join(child)),
            );
        } else {
            both_ways.push(data_home);
        }
    }
    both_ways.iter().any(overlaps)
}

/// Merge a native-mode settings `patch` (shallow, keys replace) into
/// `relative_file` inside `private_dir`, an execution-private directory awman
/// created and seeded for this launch (WI 0070, opencode-v2 `default_agent`).
/// Never receives a host settings path.
///
/// Target: the named file when it exists; else a sibling `.jsonc` of the
/// same stem, rewritten as plain JSON (valid JSONC; it is a private copy);
/// else a new file holding only the patch. A non-object root is refused.
/// Written `0600` through a private sibling and a rename. Returns a notice
/// for each key whose different value was replaced.
pub(crate) fn apply_native_settings_patch(
    private_dir: &Path,
    relative_file: &Path,
    patch: &serde_json::Value,
) -> Result<Vec<String>, EngineError> {
    use crate::data::fs::private_files::write_private_json_atomic;
    if !relative_file
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(EngineError::Config(format!(
            "invalid native settings path: {}",
            relative_file.display()
        )));
    }
    let Some(patch) = patch.as_object() else {
        return Err(EngineError::Config(
            "a native settings patch must be a JSON object".into(),
        ));
    };
    let primary = private_dir.join(relative_file);
    let jsonc = primary.with_extension("jsonc");
    let target = [&primary, &jsonc]
        .into_iter()
        .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .cloned();
    let mut root = match &target {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| EngineError::io(path, e))?;
            crate::data::jsonc::parse_tolerant(&text).map_err(|e| {
                EngineError::Config(format!(
                    "{} in the private settings copy cannot be parsed ({e}); --plan cannot \
                     select the native mode",
                    relative_file.display()
                ))
            })?
        }
        None => serde_json::Value::Object(Default::default()),
    };
    let Some(object) = root.as_object_mut() else {
        return Err(EngineError::Config(format!(
            "{} in the private settings copy is not a JSON object; --plan cannot select the \
             native mode",
            relative_file.display()
        )));
    };
    let mut notices = Vec::new();
    for (key, value) in patch {
        if let Some(previous) = object.insert(key.clone(), value.clone()) {
            if &previous != value {
                notices.push(format!(
                    "overrode {key}={previous} for this session; host configuration unchanged"
                ));
            }
        }
    }
    let path = target.unwrap_or(primary);
    if let Some(parent) = path.parent().filter(|p| !p.exists()) {
        crate::data::fs::private_files::create_private_dir(parent)?;
    }
    write_private_json_atomic(&path, &root, || Ok(()))?;
    Ok(notices)
}

impl OverlayEngine {
    pub(crate) fn profile_settings_overlays(
        &self,
        agent: &AgentName,
        def: &AgentDefinition,
        profile: &crate::engine::agent::profile_state::ProfileRunState,
        home: &str,
        materialize: bool,
    ) -> Result<(Vec<OverlaySpec>, Vec<StagedCredentialFile>), EngineError> {
        let spec = def
            .profile_state
            .as_ref()
            .ok_or_else(|| EngineError::Config("profile state layout absent".into()))?;
        let mut staged = Vec::new();
        match def.settings_mount {
            SettingsMount::Claude => self.plant_credential_file(
                agent,
                &profile.run_dir.join(".claude"),
                materialize,
                &mut staged,
            )?,
            SettingsMount::Antigravity => {
                let root = profile.run_dir.join(".gemini");
                for file in (self.secret_files_provider)(agent) {
                    super::credential_file::write_secret_file(&root, &file)
                        .map_err(|e| EngineError::io(&root, e))?;
                }
            }
            _ => {}
        }
        // CLAUDE_CONFIG_DIR places this file inside the writable directory,
        // allowing the CLI's atomic replacements. The stored profile layout
        // remains canonical; export maps the runtime file back.
        if matches!(def.settings_mount, SettingsMount::Claude) {
            use crate::data::fs::config_file::{read_config_file_within, write_config_file_within};
            let source = profile.run_dir.join(".claude.json");
            let target = profile.run_dir.join(".claude/.claude.json");
            // Replacement launches retain changes made in this same run.
            // No-follow access also refuses guest-planted links.
            if read_config_file_within(&profile.run_dir, &target)?.is_none() {
                let content = read_config_file_within(&profile.run_dir, &source)?
                    .unwrap_or_else(|| "{}".into());
                write_config_file_within(&profile.run_dir, &target, &content)?;
            }
        }
        let overlays = spec
            .roots
            .iter()
            .filter(|root| {
                !(matches!(def.settings_mount, SettingsMount::Claude)
                    && root.home_relative == ".claude.json")
            })
            .map(|r| OverlaySpec {
                host_path: profile.run_dir.join(&r.home_relative),
                container_path: Path::new(home).join(&r.home_relative),
                permission: OverlayPermission::ReadWrite,
            })
            .collect();
        Ok((overlays, staged))
    }
}
