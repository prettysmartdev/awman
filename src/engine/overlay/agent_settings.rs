//! Staging an agent's own settings directory into a container.
//!
//! Split out of `engine/overlay/mod.rs` by WI 0114 F-51. A child module of
//! `overlay`, so it reaches `OverlayEngine`'s private items unchanged.

use super::*;
use crate::data::config::host_settings::HostCopyPolicy;
use crate::data::host_settings_report::{InventoryBounds, SizeInventory};
use crate::engine::agent::definition::SettingsSource;
use crate::engine::agent::host_settings::SeedRequest;
use std::sync::atomic::AtomicBool;

/// How one launch's private settings are delivered.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SettingsDelivery<'a> {
    /// Claude's copy gets the bypass-permissions setting.
    pub yolo: bool,
    /// Plant the agent's refreshable credential file in its copy.
    pub materialize_credentials: bool,
    /// A named-project session (stricter host-settings selection).
    pub project: bool,
    pub policy: &'a HostCopyPolicy,
    pub cancelled: &'a AtomicBool,
}

/// A single bounded inspection of the same selection used by staging.
pub struct HostSettingsInventory<'a> {
    pub env: &'a crate::data::config::env::EnvSnapshot,
    pub definition: &'a AgentDefinition,
    pub project: bool,
    pub policy: &'a HostCopyPolicy,
    pub level: &'a Path,
    pub bounds: InventoryBounds,
    pub cancelled: &'a AtomicBool,
}

impl OverlayEngine {
    /// The only policy resolver used by command launches and engine fallbacks.
    pub fn host_copy_policy(
        &self,
        config: &crate::data::config::effective::EffectiveConfig,
        agent: &AgentName,
        definition: &AgentDefinition,
    ) -> Result<std::sync::Arc<HostCopyPolicy>, EngineError> {
        Ok(std::sync::Arc::new(HostCopyPolicy::resolve(
            config,
            agent.as_str(),
            &definition.host_settings_roots(),
        )?))
    }

    /// Metadata-only estimate of one selected directory level. The copy remains
    /// the authority for stable bytes and all source safety checks.
    pub fn host_settings_inventory(
        &self,
        request: HostSettingsInventory<'_>,
    ) -> Result<SizeInventory, EngineError> {
        let HostSettingsInventory {
            env,
            definition,
            project,
            policy,
            level,
            bounds,
            cancelled,
        } = request;
        let roots = definition.host_settings_roots();
        let relative = roots
            .iter()
            .filter(|root| level.starts_with(root))
            .max_by_key(|root| Path::new(root).components().count())
            .ok_or_else(|| {
                EngineError::Config("inventory path is outside this agent's settings roots".into())
            })?;
        let data_home = crate::data::fs::data_paths::data_home(env)?;
        SeedRequest {
            definition,
            policy,
            home: Some(self.auth_resolver.home()),
            data_home: Some(&data_home),
            relative,
            project,
            cancelled,
        }
        .inventory(level, &bounds)
    }

    /// Per-agent private settings copies, mounted under `container_home` so
    /// settings paths agree with every other overlay. Missing host settings
    /// start empty; agents with no settings delivery return an empty list.
    /// Each copy is owned by the returned [`StagedSettings`]: a failure part
    /// way drops (and removes) the copies already made.
    pub(crate) fn agent_settings_overlays(
        &self,
        agent: &AgentName,
        definition: &AgentDefinition,
        container_home: &Path,
        data_home: &Path,
        delivery: SettingsDelivery<'_>,
    ) -> Result<(Vec<StagedSettings>, Vec<StagedCredentialFile>), EngineError> {
        let home = self.auth_resolver.home();
        let mut out = Vec::new();
        let mut staged_credentials = Vec::new();
        let staged = |relative: &str, dir: tempfile::TempDir| StagedSettings {
            relative: PathBuf::from(relative),
            guest_path: container_home.join(relative),
            guard: crate::engine::container::options::MountGuard::new_dir(dir),
        };
        // A failed private copy is never replaced with a live host mount.
        // Returns the private copy and whether `~/<relative>` existed.
        let stage = |relative: &str| -> Result<(tempfile::TempDir, bool), EngineError> {
            // The snapshot's temporary directory is a trusted base: already
            // canonical, so anchored no-follow access to the copy succeeds.
            let parent = self.snapshot().temp_dir();
            let mut builder = tempfile::Builder::new();
            builder.prefix("awman-agent-settings-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            let tmp = builder
                .tempdir_in(&parent)
                .map_err(|e| EngineError::io(parent.as_path(), e))?;
            let existed = SeedRequest {
                definition,
                policy: delivery.policy,
                home: Some(home),
                data_home: Some(data_home),
                relative,
                project: delivery.project,
                cancelled: delivery.cancelled,
            }
            .seed(Some(tmp.path()))?;
            Ok((tmp, existed))
        };
        for source in definition.settings_sources() {
            let relative = source.relative();
            if matches!(source, SettingsSource::Aw { .. })
                && crate::engine::agent::aw::home::active(home)?.0 != relative
            {
                // Only the home aw selects. With none on the host that is an
                // empty private one, so a fork made in it can be kept.
                continue;
            }
            let (tmp, existed) = stage(relative)?;
            match source {
                SettingsSource::Claude => {
                    // With CLAUDE_CONFIG_DIR, Claude reads its global config
                    // from inside the settings directory.
                    crate::data::fs::private_files::write_private_json_atomic(
                        &tmp.path().join(".claude.json"),
                        &claude_config(home)?,
                        || Ok(()),
                    )?;
                    configure_claude_settings(tmp.path(), delivery.yolo)
                        .map_err(|e| EngineError::io(home.join(".claude/settings.json"), e))?;
                    self.plant_credential_file(
                        agent,
                        tmp.path(),
                        delivery.materialize_credentials,
                        &mut staged_credentials,
                    )?;
                }
                // An optional settings source that does not exist must not
                // introduce a mount (notably in sealed queued jobs).
                SettingsSource::Direct {
                    required: false, ..
                } if !existed => continue,
                SettingsSource::Direct { .. } => {}
                // Mounted even when nothing in it is selected: an empty
                // `~/.aw` still decides the layout.
                SettingsSource::Aw { .. } => {}
                SettingsSource::Antigravity => {
                    for secret in (self.secret_files_provider)(agent) {
                        write_secret_file(tmp.path(), &secret)
                            .map_err(|e| EngineError::io(tmp.path(), e))?;
                    }
                }
            }
            out.push(staged(relative, tmp));
        }
        Ok((out, staged_credentials))
    }

    /// Validate custom host settings before preparation with the same secure
    /// reader and budgets as staging, without creating a copy. Staging still
    /// rechecks the source because it can change after admission.
    pub fn preflight_custom_host_settings(
        &self,
        env: &crate::data::config::env::EnvSnapshot,
        definition: &AgentDefinition,
        project: bool,
        policy: &HostCopyPolicy,
        cancelled: &AtomicBool,
    ) -> Result<(), EngineError> {
        if !matches!(
            definition.origin,
            crate::engine::agent::definition::AgentOrigin::Custom { .. }
        ) {
            return Ok(());
        }
        let data_home = crate::data::fs::data_paths::data_home(env)?;
        for relative in definition.host_settings_roots() {
            SeedRequest {
                definition,
                policy,
                home: Some(self.auth_resolver.home()),
                data_home: Some(&data_home),
                relative: &relative,
                project,
                cancelled,
            }
            .seed(None)?;
        }
        Ok(())
    }

    /// Whether a named-project launch of `definition` would deliver any host
    /// settings or secret files into its private settings directories. A
    /// pure inspection of the selection [`Self::agent_settings_overlays`]
    /// copies: nothing is staged and no mount is taken. Claude always
    /// receives a generated global config.
    pub fn delivers_project_host_settings(
        &self,
        agent: &AgentName,
        definition: &AgentDefinition,
        policy: &HostCopyPolicy,
        cancelled: &AtomicBool,
    ) -> Result<bool, EngineError> {
        let home = self.auth_resolver.home();
        let data_home = crate::data::fs::data_paths::data_home(&self.snapshot())?;
        let selects = |relative: &str| {
            SeedRequest {
                definition,
                policy,
                home: Some(home),
                data_home: Some(&data_home),
                relative,
                project: true,
                cancelled,
            }
            .selects_any()
        };
        for source in definition.settings_sources() {
            let generated = match source {
                SettingsSource::Claude => true,
                SettingsSource::Antigravity => !(self.secret_files_provider)(agent).is_empty(),
                SettingsSource::Direct { .. } | SettingsSource::Aw { .. } => false,
            };
            if generated {
                return Ok(true);
            }
        }
        for relative in definition.host_settings_roots() {
            if selects(&relative)? {
                return Ok(true);
            }
        }
        Ok(false)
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
            let text = crate::data::fs::config_file::read_config_file_within(private_dir, path)
                .map_err(|e| EngineError::Config(format!("native settings transformation requires a stable regular config of at most 4 MiB (independent of the copy budget): {e}")))?
                .ok_or_else(|| EngineError::Config("private native settings disappeared before transformation".into()))?;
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
        login_files: &mut Vec<PathBuf>,
    ) -> Result<(Vec<OverlaySpec>, Vec<StagedCredentialFile>), EngineError> {
        let spec = def
            .profile_state
            .as_ref()
            .ok_or_else(|| EngineError::Config("profile state layout absent".into()))?;
        let mut staged = Vec::new();
        match def.settings_mount {
            SettingsMount::Claude => {
                use crate::data::fs::config_file::{
                    read_config_file_within, write_config_file_within,
                };
                self.plant_credential_file(
                    agent,
                    &profile.run_dir.join(".claude"),
                    materialize,
                    &mut staged,
                )?;
                login_files.extend(staged.iter().map(|file| file.path.clone()));
                // CLAUDE_CONFIG_DIR places this file inside the writable
                // directory, allowing the CLI's atomic replacements. The
                // stored profile layout remains canonical; export maps the
                // runtime file back.
                let source = profile.run_dir.join(".claude.json");
                let target = profile
                    .run_dir
                    .join(crate::engine::agent::profile_state::CLAUDE_RUNTIME_CONFIG);
                // Replacement launches retain changes made in this same run.
                // No-follow access also refuses guest-planted links.
                if read_config_file_within(&profile.run_dir, &target)?.is_none() {
                    let content = read_config_file_within(&profile.run_dir, &source)?
                        .unwrap_or_else(|| "{}".into());
                    write_config_file_within(&profile.run_dir, &target, &content)?;
                }
            }
            SettingsMount::Antigravity => {
                let root = profile.run_dir.join(".gemini");
                for file in (self.secret_files_provider)(agent) {
                    super::credential_file::write_secret_file(&root, &file)
                        .map_err(|e| EngineError::io(&root, e))?;
                    login_files.push(root.join(&file.relative_path));
                }
            }
            SettingsMount::Direct(_) | SettingsMount::Aw | SettingsMount::None => {}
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
