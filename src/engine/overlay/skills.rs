//! Skill delivery. A Default session mounts each requested global skill from
//! its own host directory; a named project receives one resolved set (its
//! selected setup source plus requested globals) in a private carrier mounted
//! over the agent's native skills directory.
//!
//! Split out of `engine/overlay/mod.rs` by WI 0114 F-51. A child module of
//! `overlay`, so it reaches `OverlayEngine`'s private items unchanged.

use super::*;

/// Whether a reviewed lease skill resolves using the normal mount search order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillStatus {
    Installed { default_library: bool },
    Missing,
}

impl OverlayEngine {
    /// Resolve installed skills without opening a session or materializing mounts.
    /// Keep the search order aligned with skill_overlays_for_with_env.
    pub fn lease_skill_status(
        env: &crate::data::config::env::EnvSnapshot,
        name: &str,
    ) -> SkillStatus {
        let resolve = || -> Option<bool> {
            let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(env, None).ok()?;
            let (library, skill) = match name.split_once('/') {
                Some((library, skill)) => {
                    validate_skill_reference_segment(library, name).ok()?;
                    validate_skill_reference_segment(skill, name).ok()?;
                    (library, Some(skill))
                }
                None => {
                    validate_skill_reference_segment(name, name).ok()?;
                    let plain = dirs.global_dir().join(name);
                    if plain.exists() {
                        return (plain.is_dir()
                            && plain.join("SKILL.md").is_file()
                            && skill_path_confined(&dirs.global_dir(), &plain))
                        .then_some(false);
                    }
                    (name, None)
                }
            };
            let library_dir = dirs.library_dir(library);
            let meta = read_library_meta(&library_dir).ok()?;
            let subdir = validate_library_subdir(&meta.subdir).ok()?;
            let mount = library_dir.join(subdir);
            let path = skill.map_or_else(|| mount.clone(), |skill| mount.join(skill));
            if !path.is_dir()
                || !skill_path_confined(&dirs.global_dir(), &path)
                || skill.is_some() && !path.join("SKILL.md").is_file()
            {
                return None;
            }
            // The builtin library's identity, as used by skill library pull.
            Some(library == "awman" && meta.owner == "prettysmartdev" && meta.repo == "awman")
        };
        match resolve() {
            Some(default_library) => SkillStatus::Installed { default_library },
            None => SkillStatus::Missing,
        }
    }

    /// Candidates for registration; admission still reviews each named request.
    pub fn lease_skill_names(
        env: &crate::data::config::env::EnvSnapshot,
        allowed: &[String],
    ) -> Vec<String> {
        let mut names = allowed.to_vec();
        // A library allow entry also authorizes each installed child. Resolve
        // candidates exactly as admission does, including plain-skill shadows.
        let mut libraries: Vec<_> = allowed
            .iter()
            .filter(|name| !name.contains('/'))
            .cloned()
            .collect();
        libraries.push("awman".into());
        if let Ok(dirs) = crate::data::fs::skill_dirs::SkillDirs::from_env(env, None) {
            for name in libraries {
                let library = dirs.library_dir(&name);
                if let Ok(meta) = read_library_meta(&library) {
                    if let Ok(subdir) = validate_library_subdir(&meta.subdir) {
                        names.push(name.clone());
                        if let Ok(entries) = std::fs::read_dir(library.join(subdir)) {
                            for entry in entries.flatten() {
                                if let Some(child) = entry.file_name().to_str() {
                                    names.push(format!("{name}/{child}"));
                                }
                            }
                        }
                    }
                }
            }
        }
        names.retain(|name| {
            // Registration labels must never advertise a name admission would
            // reject. Invalid label keys are separately omitted by HostFacts.
            let valid = crate::data::config::work_servers::validate_allow_skill_entry(name).is_ok();
            valid
                && match Self::lease_skill_status(env, name) {
                    SkillStatus::Missing => false,
                    SkillStatus::Installed { default_library } => {
                        default_library
                            || allowed.iter().any(|entry| {
                                entry == name
                                    || name
                                        .strip_prefix(entry)
                                        .is_some_and(|tail| tail.starts_with('/'))
                            })
                    }
                }
        });
        names.sort();
        names.dedup();
        names
    }

    /// Build overlay specs for the global skills directory, mapping it to the
    /// agent's native skills/commands path inside the container (read-only).
    pub fn skill_overlays(
        &self,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
        git_root: &Path,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        // Early return when no skills requested.
        if !include_all && names.is_empty() {
            return Ok(vec![]);
        }
        let definition = resolve_definition(&self.snapshot(), agent, git_root);
        self.skill_overlays_for(
            definition.as_deref(),
            agent,
            include_all,
            names,
            container_home_override,
            git_root,
        )
    }

    /// [`Self::skill_overlays`] for an already-resolved definition. With
    /// `None`, skill overlays are skipped with a warning.
    pub(crate) fn skill_overlays_for(
        &self,
        definition: Option<&AgentDefinition>,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
        git_root: &Path,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        self.skill_overlays_for_with_env(
            &self.snapshot(),
            definition,
            agent,
            include_all,
            names,
            container_home_override,
            git_root,
        )
    }

    /// Default-session delivery: one read-only mount per requested skill under
    /// the agent's native skills directory, or the whole global skills
    /// directory for `skill(*)`. Named projects use
    /// [`Self::resolved_skill_overlays`] instead.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn skill_overlays_for_with_env(
        &self,
        env: &crate::data::config::env::EnvSnapshot,
        definition: Option<&AgentDefinition>,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
        git_root: &Path,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        if !include_all && names.is_empty() {
            return Ok(vec![]);
        }
        let Some(native) = definition.and_then(|def| def.skills_mount.as_deref()) else {
            tracing::warn!(
                agent = agent.as_str(),
                "agent has no skills directory; skill overlays are skipped"
            );
            return Ok(vec![]);
        };
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(env, None)
            .map_err(EngineError::Data)?;
        let container_home = container_home_override.clone().unwrap_or_else(|| {
            detect_container_home(self.auth_resolver.home(), agent.as_str(), git_root)
                .unwrap_or_else(|| "/root".into())
        });
        let destination = PathBuf::from(format!(
            "{}/{}",
            container_home.trim_end_matches('/'),
            native.trim_start_matches('/')
        ));
        let mount = |host_path: PathBuf, container_path: PathBuf| OverlaySpec {
            host_path,
            container_path,
            permission: OverlayPermission::ReadOnly,
        };
        let global = dirs.global_dir();
        if include_all {
            if !global.is_dir() {
                tracing::warn!(
                    path = %global.display(),
                    "no global skills directory; skill(*) mounts nothing"
                );
                return Ok(vec![]);
            }
            return Ok(vec![mount(global, destination)]);
        }
        let mut mounts = Vec::new();
        for name in names {
            let (library, skill) = match name.split_once('/') {
                Some((library, skill)) => (library, Some(skill)),
                None => (name.as_str(), None),
            };
            validate_skill_reference_segment(library, name)?;
            if let Some(skill) = skill {
                validate_skill_reference_segment(skill, name)?;
            }
            let plain = global.join(library);
            // A hand-authored skill wins over a library of the same name.
            let source = if skill.is_none() && plain.exists() {
                plain
            } else {
                let library_dir = dirs.library_dir(library);
                let meta = read_library_meta(&library_dir).map_err(|error| {
                    EngineError::Other(format!(
                        "named skill '{name}' not found: no skill or readable pulled library \
                         '{library}' under {} ({error})",
                        global.display()
                    ))
                })?;
                let root = library_dir.join(validate_library_subdir(&meta.subdir)?);
                match skill {
                    None => root,
                    Some(skill) => {
                        let path = root.join(skill);
                        if !path.join("SKILL.md").is_file() {
                            return Err(EngineError::Other(format!(
                                "named skill '{name}' not found: pulled library '{library}' has \
                                 no skill '{skill}' with a SKILL.md"
                            )));
                        }
                        path
                    }
                }
            };
            if !source.is_dir() || !skill_path_confined(&global, &source) {
                return Err(EngineError::Other(format!(
                    "named skill '{name}' is not a directory inside {}",
                    global.display()
                )));
            }
            // Mount exactly the path that was checked: the canonical one, so
            // an entry swapped for a link after the check is not followed.
            let checked = source
                .canonicalize()
                .map_err(|e| EngineError::io(&source, e))?;
            mounts.push(mount(
                checked,
                PathBuf::from(format!("{}/{}", destination.display(), name)),
            ));
        }
        Ok(mounts)
    }

    /// Named-project delivery. Both stdio and ACP use this native-directory
    /// carrier; the source bytes have already passed the same resolver
    /// discovery uses.
    #[allow(clippy::too_many_arguments)]
    pub fn resolved_skill_overlays(
        &self,
        dirs: &crate::data::fs::skill_dirs::SkillDirs,
        definition: Option<&AgentDefinition>,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
        git_root: &Path,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        let resolved = dirs
            .resolve(include_all, names)
            .map_err(EngineError::Data)?;
        if resolved.files.is_empty()
            && (dirs.repo_dir().is_none()
                || definition.is_some_and(|def| def.skills_mount.is_none()))
        {
            return Ok(vec![]);
        }
        let rel = definition
            .and_then(|def| def.skills_mount.as_deref())
            .ok_or_else(|| {
                EngineError::Config(format!(
                    "skill_delivery_unsupported: {} has no native skill directory",
                    agent.as_str()
                ))
            })?;
        if rel.is_empty()
            || !Path::new(rel)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(EngineError::Config(
                "skill_delivery_unsupported: invalid native skill directory".into(),
            ));
        }
        let container_home = container_home_override.clone().unwrap_or_else(|| {
            detect_container_home(self.auth_resolver.home(), agent.as_str(), git_root)
                .unwrap_or_else(|| "/root".into())
        });
        let tmp = tempfile::Builder::new()
            .prefix("awman-skills-")
            .tempdir()
            .map_err(|e| EngineError::Config(format!("skill staging failed: {e}")))?;
        for (path, bytes) in resolved.files {
            let target = tmp.path().join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| EngineError::io(parent, e))?;
            }
            std::fs::write(&target, bytes).map_err(|e| EngineError::io(&target, e))?;
        }
        let guard = crate::engine::container::options::MountGuard::new_dir(tmp);
        let host_path = guard.host_path().to_path_buf();
        self.skill_carriers
            .lock()
            .map_err(|_| EngineError::Config("skill carrier lock unavailable".into()))?
            .insert(host_path.clone(), guard);
        Ok(vec![OverlaySpec {
            host_path,
            container_path: Path::new(&container_home).join(rel),
            permission: OverlayPermission::ReadOnly,
        }])
    }

    /// Hand the carrier's ownership to the launch that mounts it (runtime
    /// create, admission and confirmed exit); an ordinary OverlaySpec alone
    /// cannot prove execution-private storage. The engine keeps no copy: the
    /// staged skill bytes are removed when that launch releases the guard,
    /// instead of living as long as a daemon or TUI process.
    pub(crate) fn take_skill_mount_guard(
        &self,
        path: &Path,
    ) -> Result<Option<crate::engine::container::options::MountGuard>, EngineError> {
        Ok(self
            .skill_carriers
            .lock()
            .map_err(|_| EngineError::Config("skill carrier lock unavailable".into()))?
            .remove(path))
    }

    /// How many staged skill carriers are waiting for a launch to take them.
    pub fn pending_skill_carriers(&self) -> usize {
        self.skill_carriers
            .lock()
            .map_or(0, |carriers| carriers.len())
    }
}

fn skill_path_confined(root: &Path, path: &Path) -> bool {
    match (root.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => false,
    }
}

/// A staged native settings root must not hide the separately resolved skills
/// carrier. Split only its siblings; never retain host-native skill discovery.
impl OverlayEngine {
    pub(super) fn separate_skill_settings_mount(
        &self,
        mounts: &mut HashMap<String, OverlaySpec>,
        settings_keys: &std::collections::HashSet<String>,
        skill: &OverlaySpec,
    ) -> Result<(), EngineError> {
        let ancestors: Vec<_> = mounts
            .iter()
            .filter(|(key, m)| {
                settings_keys.contains(*key)
                    && skill.container_path != m.container_path
                    && skill.container_path.starts_with(&m.container_path)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in ancestors {
            let mut parent = mounts.remove(&key).expect("listed mount");
            let private = self
                .sanitized
                .lock()
                .map_err(|_| EngineError::Config("skill settings staging lock unavailable".into()))?
                .iter()
                .any(|dir| parent.host_path.starts_with(dir.path()));
            if !private {
                // Splitting a mutable host settings root into child mounts would
                // follow agent-planted child symlinks at runtime mount time. Freeze
                // it first using the same bounded no-follow reader as skills.
                let files = crate::data::fs::skill_dirs::snapshot_tree(&parent.host_path, false)
                    .map_err(EngineError::Data)?;
                let tmp = tempfile::Builder::new()
                    .prefix("awman-skill-settings-")
                    .tempdir()
                    .map_err(|e| {
                        EngineError::Config(format!("skill settings staging failed: {e}"))
                    })?;
                for (relative, bytes) in files {
                    let target = tmp.path().join(relative);
                    if let Some(dir) = target.parent() {
                        std::fs::create_dir_all(dir).map_err(|e| EngineError::io(dir, e))?;
                    }
                    std::fs::write(&target, bytes).map_err(|e| EngineError::io(&target, e))?;
                }
                parent.host_path = self.retain_tempdir(tmp);
            }
            let mut pending = vec![parent];
            while let Some(parent) = pending.pop() {
                for entry in std::fs::read_dir(&parent.host_path)
                    .map_err(|e| EngineError::io(&parent.host_path, e))?
                {
                    let entry = entry.map_err(|e| EngineError::io(&parent.host_path, e))?;
                    let guest = parent.container_path.join(entry.file_name());
                    if guest == skill.container_path {
                        continue;
                    }
                    let kind = entry
                        .file_type()
                        .map_err(|e| EngineError::io(entry.path(), e))?;
                    if kind.is_symlink() || (!kind.is_dir() && !kind.is_file()) {
                        return Err(EngineError::Config(
                            "skill settings contain a symlink or special file".into(),
                        ));
                    }
                    let spec = OverlaySpec {
                        host_path: entry.path(),
                        container_path: guest,
                        permission: parent.permission,
                    };
                    if skill.container_path.starts_with(&spec.container_path) {
                        pending.push(spec);
                        continue;
                    }
                    mounts.insert(OverlayPathResolver::conflict_key(&spec.host_path), spec);
                }
            }
        }
        Ok(())
    }
}
pub(super) fn validate_skill_mount(
    mounts: &HashMap<String, OverlaySpec>,
    skill: &OverlaySpec,
) -> Result<(), EngineError> {
    let guest = OverlayPathResolver::normalize_lexically(&skill.container_path);
    for mount in mounts.values() {
        let other = OverlayPathResolver::normalize_lexically(&mount.container_path);
        if guest.starts_with(&other) || other.starts_with(&guest) {
            return Err(EngineError::Config(
                "skill delivery collides with another mount".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod lease_skill_tests {
    use super::*;
    use crate::data::fs::skill_library::{write_library_meta, SkillLibraryMeta};

    #[test]
    fn installed_skill_review_matches_mount_resolution_and_verifies_builtin_identity() {
        let sandbox = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component("engine::overlay::skills::lease_skill_tests::installed_skill_review_matches_mount_resolution_and_verifies_builtin_identity"));
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.root().join("data").to_string_lossy().into_owned(),
        )]);
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(&env, None).unwrap();
        let library = dirs.library_dir("awman");
        let skill = library.join("skills/planner");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "planner").unwrap();
        let mut meta = SkillLibraryMeta {
            source: "https://github.com/prettysmartdev/awman".into(),
            owner: "prettysmartdev".into(),
            repo: "awman".into(),
            subdir: "skills".into(),
            sparse: true,
        };
        write_library_meta(&library, &meta).unwrap();
        assert_eq!(
            OverlayEngine::lease_skill_status(&env, "awman/planner"),
            SkillStatus::Installed {
                default_library: true
            }
        );
        assert_eq!(
            OverlayEngine::lease_skill_names(&env, &[]),
            ["awman", "awman/planner"]
        );
        assert_eq!(
            OverlayEngine::lease_skill_status(&env, "awman/missing"),
            SkillStatus::Missing
        );
        for name in ["awman/..", "../planner", "awman/a/b"] {
            assert_eq!(
                OverlayEngine::lease_skill_status(&env, name),
                SkillStatus::Missing
            );
        }
        meta.owner = "different-owner".into();
        write_library_meta(&library, &meta).unwrap();
        assert_eq!(
            OverlayEngine::lease_skill_status(&env, "awman/planner"),
            SkillStatus::Installed {
                default_library: false
            }
        );
        assert!(OverlayEngine::lease_skill_names(&env, &[]).is_empty());
        meta.owner = "prettysmartdev".into();
        write_library_meta(&library, &meta).unwrap();
        let plain = dirs.global_dir().join("awman");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("SKILL.md"), "local shadow").unwrap();
        assert_eq!(
            OverlayEngine::lease_skill_status(&env, "awman"),
            SkillStatus::Installed {
                default_library: false
            }
        );
        assert_eq!(
            OverlayEngine::lease_skill_names(&env, &[]),
            ["awman/planner"]
        );
        assert_eq!(
            OverlayEngine::lease_skill_names(&env, &["awman".into()]),
            ["awman", "awman/planner"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_mark_a_skill_outside_the_library_as_installed() {
        let sandbox = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component("engine::overlay::skills::lease_skill_tests::a_symlink_cannot_mark_a_skill_outside_the_library_as_installed"));
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.root().join("data").to_string_lossy().into_owned(),
        )]);
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(&env, None).unwrap();
        std::fs::create_dir_all(dirs.global_dir()).unwrap();
        std::fs::write(sandbox.work().join("SKILL.md"), "outside").unwrap();
        std::os::unix::fs::symlink(sandbox.work(), dirs.global_dir().join("escape")).unwrap();
        assert_eq!(
            OverlayEngine::lease_skill_status(&env, "escape"),
            SkillStatus::Missing
        );
    }
}
