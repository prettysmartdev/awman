//! Skill delivery. A Default session mounts each requested global skill from
//! its own host directory; a named project receives one resolved set (its
//! selected setup source plus requested globals) in a private carrier mounted
//! over the agent's native skills directory.
//!
//! Split out of `engine/overlay/mod.rs` by WI 0114 F-51. A child module of
//! `overlay`, so it reaches `OverlayEngine`'s private items unchanged.

use super::*;
use crate::data::skill_warning::*;

/// Native delivery plus the structured notices and original source paths.
#[derive(Debug, Default)]
pub struct SkillDelivery {
    pub overlays: Vec<OverlaySpec>,
    pub warnings: Vec<SkillWarning>,
    pub sources: Vec<SkillSide>,
}

fn validate_native_skill_path(path: &str) -> Result<(), EngineError> {
    if path.is_empty()
        || !Path::new(path)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return Err(EngineError::Config(
            "skill_delivery_unsupported: invalid native skill directory".into(),
        ));
    }
    Ok(())
}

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
    /// land on the same name produce a warning with a deterministic winner. Named
    /// projects use [`Self::resolved_skill_overlays`] instead.
    pub(crate) fn skill_overlays_for_with_env(
        &self,
        env: &crate::data::config::env::EnvSnapshot,
        definition: Option<&AgentDefinition>,
        agent: &AgentName,
        include_all: bool,
        names: &[String],
        container_home_override: &Option<String>,
    ) -> Result<SkillDelivery, EngineError> {
        use crate::data::fs::skill_dirs::{delivered_collision, skill_precedence};
        let mut delivery = SkillDelivery::default();
        if !include_all && names.is_empty() {
            return Ok(delivery);
        }
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(env, None)
            .map_err(EngineError::Data)?;
        let global = dirs.global_dir();
        let mut skills = Vec::new();
        let libraries = dirs.list_libraries();
        if include_all {
            // The managed `.library` (a dot entry) is never part of `*`.
            skills.extend(skill_children(&global, &global, None)?);
        }
        for name in names {
            skills.extend(named_skill_sources(&dirs, name)?);
        }
        if skills.is_empty() {
            // `skill(*)` with no hand-authored skills has nothing to deliver.
            tracing::warn!(
                path = %global.display(),
                "no global skills; skill(*) mounts nothing"
            );
            return Ok(delivery);
        }
        let native = definition.and_then(|def| def.skills_mount.as_deref()).ok_or_else(|| EngineError::Config(format!("skill_delivery_unsupported: agent '{agent}' has no native skills directory; remove the skill() overlay, or set settings.skills_dir in its definition")))?;
        validate_native_skill_path(native)?;
        // Exact requests beat bulk; global plain skills then beat libraries;
        // two libraries are ordered by slug. One canonical source reached
        // more than once is one candidate, regardless of overlay order.
        skills.sort_by_key(|skill| {
            skill_precedence(
                false,
                names.contains(&skill.reference),
                skill.library.as_deref(),
            )
        });
        let container_home = container_home_override
            .clone()
            .unwrap_or_else(|| crate::engine::container::DEFAULT_CONTAINER_HOME.into());
        let destination = Path::new(&container_home).join(native);
        let mut delivered: std::collections::BTreeMap<String, DefaultSkill> = Default::default();
        let mut seen = std::collections::BTreeSet::new();
        for skill in skills {
            if !seen.insert((skill.name.clone(), skill.source.clone())) {
                continue;
            }
            if let Some(winner) = delivered.get(&skill.name) {
                delivery
                    .warnings
                    .push(delivered_collision(winner.side(names), skill.side(names)));
            } else {
                delivered.insert(skill.name.clone(), skill);
            }
        }
        for library in libraries {
            // A plain skill shadows a whole library only when the library
            // was requested by name; `*` never includes libraries.
            if names.contains(&library) && global.join(&library).exists() {
                if let Some(winner) = delivered.get(&library) {
                    delivery.warnings.push(delivered_collision(
                        winner.side(names),
                        SkillSide::folder(
                            dirs.library_dir(&library).as_path(),
                            SkillSourceKind::Library {
                                library: library.clone(),
                            },
                        ),
                    ));
                }
            }
        }
        for (name, skill) in delivered {
            delivery.sources.push(skill.side(names));
            delivery.overlays.push(OverlaySpec {
                host_path: skill.source,
                container_path: destination.join(name),
                permission: OverlayPermission::ReadOnly,
            });
        }
        Ok(delivery)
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
    ) -> Result<SkillDelivery, EngineError> {
        let resolved = dirs
            .resolve(include_all, names)
            .map_err(EngineError::Data)?;
        let mut delivery = SkillDelivery {
            warnings: resolved.warnings,
            sources: resolved.origins.into_values().collect(),
            ..Default::default()
        };
        let Some(rel) = definition.and_then(|def| def.skills_mount.as_deref()) else {
            // A named skill always resolves (or failed above). `skill(*)`
            // is refused only when it actually requested something to
            // deliver; with no global skills it has nothing to deliver.
            let requested = !names.is_empty()
                || (include_all
                    && delivery
                        .sources
                        .iter()
                        .any(|side| side.source != SkillSourceKind::SelectedSetup));
            if requested {
                return Err(EngineError::Config(format!(
                    "skill_delivery_unsupported: {agent} has no native skill directory"
                )));
            }
            if !resolved.files.is_empty() {
                delivery.warnings.push(SkillWarning::notice(
                    SkillWarningKind::NoNativeSkillsDirectory,
                    SkillSide::folder(
                        dirs.repo_dir().unwrap_or_default(),
                        SkillSourceKind::SelectedSetup,
                    ),
                    SkillResolution::SetSkillsDir {
                        agent: agent.to_string(),
                    },
                ));
            }
            delivery.sources.clear();
            return Ok(delivery);
        };
        if resolved.files.is_empty() && dirs.repo_dir().is_none() {
            return Ok(delivery);
        }
        validate_native_skill_path(rel)?;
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
        delivery.overlays.push(OverlaySpec {
            host_path,
            container_path: Path::new(&container_home).join(rel),
            permission: OverlayPermission::ReadOnly,
        });
        Ok(delivery)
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
    library: Option<String>,
    name: String,
    reference: String,
    source: PathBuf,
}

impl DefaultSkill {
    fn side(&self, names: &[String]) -> SkillSide {
        let source = if names.contains(&self.reference) {
            SkillSourceKind::Overlay {
                reference: self.reference.clone(),
            }
        } else if let Some(library) = &self.library {
            SkillSourceKind::Library {
                library: library.clone(),
            }
        } else {
            SkillSourceKind::Global
        };
        SkillSide {
            skills: vec![self.name.clone()],
            path: self.source.clone(),
            source,
        }
    }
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
        library: confine
            .parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == ".library"))
            .and_then(|_| confine.file_name())
            .map(|name| name.to_string_lossy().into_owned()),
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

/// Host skills are inspected by path only; no skill bodies enter a notice.
pub(super) fn host_skill_warnings(
    env: &crate::data::config::env::EnvSnapshot,
    definition: &AgentDefinition,
    agent: &AgentName,
    sources: &[SkillSide],
) -> Vec<SkillWarning> {
    use crate::data::fs::skill_dirs::host_skill_exists;
    let Some(home) = env.home_dir() else {
        return Vec::new();
    };
    let mut paths: std::collections::BTreeSet<&str> =
        definition.skills_mount.as_deref().into_iter().collect();
    if let Some(spec) = &definition.host_settings {
        paths.extend(spec.skill_paths.iter().map(String::as_str));
    }
    let mut warnings = Vec::new();
    for source in sources {
        for name in &source.skills {
            for native in &paths {
                let relative = Path::new(native).join(name);
                if host_skill_exists(&home, &relative) {
                    warnings.push(SkillWarning {
                        kind: SkillWarningKind::AgentSettingsReplaced,
                        subject: source.clone(),
                        other: Some(SkillSide {
                            skills: vec![name.clone()],
                            path: home.join(relative),
                            source: SkillSourceKind::AgentSettings {
                                agent: agent.to_string(),
                            },
                        }),
                        outcome: SkillOutcome::SubjectWins,
                        resolution: match &source.source {
                            SkillSourceKind::Overlay { reference } => {
                                SkillResolution::ChangeSkillOverlay {
                                    reference: reference.clone(),
                                }
                            }
                            _ => SkillResolution::RenameOrRemoveSkill,
                        },
                    });
                }
            }
        }
    }
    warnings
}

#[cfg(test)]
mod default_delivery_tests {
    use super::*;
    use crate::data::fs::skill_library::{write_library_meta, SkillLibraryMeta};

    fn skill(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    /// `skill(*)` delivers hand-authored skills only, and with none it has
    /// nothing to deliver, so an agent without a skills directory is not
    /// refused for it. A library is delivered only when named.
    #[test]
    fn bulk_requests_never_include_libraries_and_empty_bulk_needs_no_native_dir() {
        let sandbox = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component("engine::overlay::skills::default_delivery_tests::bulk_requests_never_include_libraries_and_empty_bulk_needs_no_native_dir"));
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.root().join("data").to_string_lossy().into_owned(),
        )]);
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(&env, None).unwrap();
        let library = dirs.library_dir("team");
        skill(&library.join("skills/review"), "library");
        write_library_meta(
            &library,
            &SkillLibraryMeta {
                source: "https://example.com/o/r".into(),
                owner: "o".into(),
                repo: "r".into(),
                subdir: "skills".into(),
                sparse: true,
            },
        )
        .unwrap();
        let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(sandbox.home()));
        let agent = AgentName::new("custom").unwrap();
        let mut definition = crate::engine::agent::first_party::first_party("codex").unwrap();
        definition.skills_mount = None;
        let home = Some("/home/agent".to_string());
        let empty = engine
            .skill_overlays_for_with_env(&env, Some(&definition), &agent, true, &[], &home)
            .unwrap();
        assert!(empty.overlays.is_empty() && empty.warnings.is_empty());
        let refused = engine
            .skill_overlays_for_with_env(
                &env,
                Some(&definition),
                &agent,
                false,
                &["team".into()],
                &home,
            )
            .unwrap_err();
        assert!(refused.to_string().contains("skill_delivery_unsupported"));

        let codex = crate::engine::agent::first_party::first_party("codex").unwrap();
        skill(&dirs.global_dir().join("plain"), "plain");
        // A plain skill named like the library shadows it only when the
        // library is requested by name.
        skill(&dirs.global_dir().join("team"), "plain team");
        let bulk = engine
            .skill_overlays_for_with_env(&env, Some(&codex), &agent, true, &[], &home)
            .unwrap();
        let names: Vec<_> = bulk
            .overlays
            .iter()
            .map(|m| m.container_path.file_name().unwrap().to_owned())
            .collect();
        assert_eq!(names, ["plain", "team"]);
        assert!(bulk.warnings.is_empty(), "{:?}", bulk.warnings);
        let named = engine
            .skill_overlays_for_with_env(&env, Some(&codex), &agent, true, &["team".into()], &home)
            .unwrap();
        assert_eq!(named.overlays.len(), 2);
        assert_eq!(named.warnings.len(), 1);
        assert_eq!(
            named.warnings[0].kind,
            SkillWarningKind::DeliveredNameCollision
        );
    }
}
