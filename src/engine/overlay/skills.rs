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

    /// Default-session delivery: one read-only mount per delivered skill,
    /// directly under the agent's native skills directory
    /// (`<native>/<skill>/SKILL.md`, the one depth every agent discovers).
    /// `skill(*)` delivers each hand-authored global skill; `skill(LIB)`
    /// delivers each skill of a pulled library under its own name, and
    /// `skill(LIB/SKILL)` that one skill. Two different skills that would
    /// land on the same name are refused, never silently shadowed. Named
    /// projects use [`Self::resolved_skill_overlays`] instead.
    pub(crate) fn skill_overlays_for_with_env(
        &self,
        env: &crate::data::config::env::EnvSnapshot,
        definition: Option<&AgentDefinition>,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
    ) -> Result<Vec<OverlaySpec>, EngineError> {
        if !include_all && names.is_empty() {
            return Ok(vec![]);
        }
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(env, None)
            .map_err(EngineError::Data)?;
        let global = dirs.global_dir();
        let mut skills = Vec::new();
        if include_all {
            // The managed `.library` (a dot entry) is never part of `*`.
            skills.extend(skill_children(&global, &global, None)?);
        }
        for name in names {
            skills.extend(named_skill_sources(&dirs, name)?);
        }
        if skills.is_empty() {
            tracing::warn!(
                path = %global.display(),
                "no global skills; skill(*) mounts nothing"
            );
            return Ok(vec![]);
        }
        let Some(native) = definition.and_then(|def| def.skills_mount.as_deref()) else {
            return Err(EngineError::Config(format!(
                "skill_delivery_unsupported: agent '{}' has no native skills directory, so its \
                 skill() overlays cannot be delivered; remove the skill() overlay, or set \
                 skills_dir in a custom agent definition",
                agent.as_str()
            )));
        };
        let container_home = container_home_override
            .clone()
            .unwrap_or_else(|| crate::engine::container::DEFAULT_CONTAINER_HOME.into());
        let destination = Path::new(&container_home).join(native.trim_start_matches('/'));
        // Flat name -> (reference that delivered it, canonical source).
        let mut delivered: std::collections::BTreeMap<String, (String, PathBuf)> =
            Default::default();
        for skill in skills {
            match delivered.get(&skill.name) {
                Some((_, source)) if *source == skill.source => {}
                Some((other, _)) => {
                    return Err(EngineError::Config(format!(
                        "skill name collision: '{}' is delivered by both skill({other}) and \
                         skill({}); an agent sees one skill per name, so request only one of them",
                        skill.name, skill.reference
                    )));
                }
                None => {
                    delivered.insert(skill.name, (skill.reference, skill.source));
                }
            }
        }
        Ok(delivered
            .into_iter()
            .map(|(name, (_, source))| OverlaySpec {
                host_path: source,
                container_path: destination.join(name),
                permission: OverlayPermission::ReadOnly,
            })
            .collect())
    }

    /// Named-project delivery. Both stdio and ACP use this native-directory
    /// carrier; the source bytes have already passed the same resolver
    /// discovery uses.
    pub fn resolved_skill_overlays(
        &self,
        dirs: &crate::data::fs::skill_dirs::SkillDirs,
        definition: Option<&AgentDefinition>,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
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
        let container_home = container_home_override
            .clone()
            .unwrap_or_else(|| crate::engine::container::DEFAULT_CONTAINER_HOME.into());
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

/// One skill a Default session delivers: its name in the agent's native
/// skills directory, the `skill()` reference that asked for it, and the
/// canonical directory its confinement check approved (mounted exactly, so
/// an entry swapped for a link after the check is not followed).
struct DefaultSkill {
    name: String,
    reference: String,
    source: PathBuf,
}

/// The skill directories `name` (a `skill()` reference) delivers.
fn named_skill_sources(
    dirs: &crate::data::fs::skill_dirs::SkillDirs,
    name: &str,
) -> Result<Vec<DefaultSkill>, EngineError> {
    let (library, skill) = match name.split_once('/') {
        Some((library, skill)) => (library, Some(skill)),
        None => (name, None),
    };
    validate_skill_reference_segment(library, name)?;
    if let Some(skill) = skill {
        validate_skill_reference_segment(skill, name)?;
    }
    let global = dirs.global_dir();
    let plain = global.join(library);
    // A hand-authored skill wins over a library of the same name.
    if skill.is_none() && std::fs::symlink_metadata(&plain).is_ok() {
        return Ok(vec![checked_skill(&global, &plain, library, name)?
            .ok_or_else(|| {
                EngineError::Config(format!(
                    "named skill '{name}' is not a skill: {} has no SKILL.md",
                    plain.display()
                ))
            })?]);
    }
    let library_dir = dirs.library_dir(library);
    let meta = read_library_meta(&library_dir).map_err(|error| {
        EngineError::Other(format!(
            "named skill '{name}' not found: no skill or readable pulled library \
             '{library}' under {} ({error})",
            global.display()
        ))
    })?;
    let root = library_dir.join(validate_library_subdir(&meta.subdir)?);
    let skills = match skill {
        Some(skill) => checked_skill(&library_dir, &root.join(skill), skill, name)?
            .into_iter()
            .collect(),
        None => skill_children(&root, &library_dir, Some(name))?,
    };
    if skills.is_empty() {
        return Err(EngineError::Other(match skill {
            Some(skill) => format!(
                "named skill '{name}' not found: pulled library '{library}' has no skill \
                 '{skill}' with a SKILL.md"
            ),
            None => format!(
                "named skill '{name}' not found: pulled library '{library}' has no skill \
                 directories with a SKILL.md under {}",
                root.display()
            ),
        }));
    }
    Ok(skills)
}

/// Every skill directly inside `root` (`<root>/<skill>/SKILL.md`), each
/// confined to `confine`. Dot entries and entries without a SKILL.md (a
/// README, a license, the managed `.library`) are not skills.
fn skill_children(
    root: &Path,
    confine: &Path,
    reference: Option<&str>,
) -> Result<Vec<DefaultSkill>, EngineError> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(EngineError::io(root, e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| EngineError::io(root, e))?;
        if let Some(name) = entry.file_name().to_str() {
            if !name.starts_with('.') {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    let mut skills = Vec::new();
    for name in names {
        let reference = reference.map_or_else(|| name.clone(), |r| format!("{r}/{name}"));
        if let Some(skill) = checked_skill(confine, &root.join(&name), &name, &reference)? {
            skills.push(skill);
        }
    }
    Ok(skills)
}

/// `path` as a skill named `name`: `None` when it is not a directory holding
/// a SKILL.md; refused when it resolves outside `confine`.
fn checked_skill(
    confine: &Path,
    path: &Path,
    name: &str,
    reference: &str,
) -> Result<Option<DefaultSkill>, EngineError> {
    if !path.is_dir() || !path.join("SKILL.md").is_file() {
        return Ok(None);
    }
    if !skill_path_confined(confine, path) {
        return Err(EngineError::Config(format!(
            "named skill '{reference}' resolves outside {}; links out of the skill library \
             are not followed",
            confine.display()
        )));
    }
    let source = path.canonicalize().map_err(|e| EngineError::io(path, e))?;
    Ok(Some(DefaultSkill {
        name: name.to_owned(),
        reference: reference.to_owned(),
        source,
    }))
}

fn skill_path_confined(root: &Path, path: &Path) -> bool {
    match (root.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => false,
    }
}

/// Keep private settings as directories: agents save configuration by atomic
/// rename, which cannot replace a bind-mounted individual file.
impl OverlayEngine {
    /// Validate delivering `skill` inside a private settings mount (a staged
    /// copy or a profile's run directory, the `settings_keys`), creating its
    /// directory there. Returns the (settings, skill) guest paths of each
    /// such nesting; any other overlap is refused.
    pub(super) fn prepare_nested_skill_mount(
        &self,
        mounts: &HashMap<String, OverlaySpec>,
        settings_keys: &std::collections::HashSet<String>,
        skill: &OverlaySpec,
    ) -> Result<Vec<(PathBuf, PathBuf)>, EngineError> {
        let guest = OverlayPathResolver::normalize_lexically(&skill.container_path);
        let mut nested = Vec::new();
        for (key, parent) in mounts {
            let other = OverlayPathResolver::normalize_lexically(&parent.container_path);
            if !guest.starts_with(&other) && !other.starts_with(&guest) {
                continue;
            }
            let private = settings_keys.contains(key);
            if !private || guest == other || !guest.starts_with(&other) {
                return Err(EngineError::Config(
                    "skill delivery collides with another mount".into(),
                ));
            }
            let mut target = parent.host_path.clone();
            for part in guest.strip_prefix(&other).expect("descendant").components() {
                if !matches!(part, std::path::Component::Normal(_)) {
                    return Err(EngineError::Config("invalid native skill directory".into()));
                }
                target.push(part);
                match std::fs::symlink_metadata(&target) {
                    Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                    Ok(_) => {
                        return Err(EngineError::Config(
                            "native skill directory is not a private directory".into(),
                        ))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&target).map_err(|e| EngineError::io(&target, e))?;
                    }
                    Err(e) => return Err(EngineError::io(&target, e)),
                }
            }
            nested.push((parent.container_path.clone(), skill.container_path.clone()));
        }
        Ok(nested)
    }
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
