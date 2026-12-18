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

/// What a launch asks skill delivery to carry. No I/O or staging is needed
/// to validate a resolved delivery against a definition.
pub struct SkillDeliveryCheck<'a> {
    pub names: &'a [String],
    pub project: bool,
    pub delivers_files: bool,
    pub bulk_requested: bool,
}

impl OverlayEngine {
    /// Default bulk delivery uses hand-authored globals only. Reuse its
    /// source discovery here so an empty request still needs no destination.
    pub fn preflight_default_skill_delivery(
        env: &crate::data::config::env::EnvSnapshot,
        definition: &AgentDefinition,
        agent: &AgentName,
        include_all: bool,
    ) -> Result<(), EngineError> {
        if include_all && definition.skills_mount.is_none() {
            let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(env, None)?;
            let global = dirs.global_dir();
            if !skill_children(&global, &global, None)?.is_empty() {
                return Err(EngineError::SkillDeliveryUnsupported {
                    agent: agent.to_string(),
                    requested: Vec::new(),
                });
            }
        }
        Ok(())
    }

    pub fn check_skill_delivery(
        definition: &AgentDefinition,
        agent: &AgentName,
        check: &SkillDeliveryCheck<'_>,
    ) -> Result<(), EngineError> {
        let Some(skills) = definition.skills_mount.as_deref() else {
            return if !check.names.is_empty() || check.project && check.bulk_requested {
                Err(EngineError::SkillDeliveryUnsupported {
                    agent: agent.to_string(),
                    requested: check.names.to_vec(),
                })
            } else {
                Ok(())
            };
        };
        if check.project && check.delivers_files {
            for source in definition.settings_sources() {
                let settings = source.relative();
                if Path::new(settings).starts_with(skills) {
                    return Err(EngineError::SkillDestinationConflict {
                        agent: agent.to_string(),
                        skills_dir: skills.to_owned(),
                        settings_dir: settings.to_owned(),
                        contains: skills != settings,
                    });
                }
            }
        }
        Ok(())
    }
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
        if let Some(definition) = definition {
            Self::check_skill_delivery(
                definition,
                agent,
                &SkillDeliveryCheck {
                    names,
                    project: false,
                    delivers_files: false,
                    bulk_requested: false,
                },
            )?;
        } else if !names.is_empty() {
            return Err(EngineError::SkillDeliveryUnsupported {
                agent: agent.to_string(),
                requested: names.to_vec(),
            });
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
            // `skill(*)` with no hand-authored skills has nothing to deliver.
            return Ok(delivery);
        }
        let native = definition
            .and_then(|def| def.skills_mount.as_deref())
            .ok_or_else(|| EngineError::SkillDeliveryUnsupported {
                agent: agent.to_string(),
                requested: names.to_vec(),
            })?;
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
        // These are Linux guest paths even when the host is Windows.
        let destination = format!("{}/{native}", container_home.trim_end_matches('/'));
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
        for (name, skill) in delivered {
            // Default bulk never requests libraries. Only a named plain
            // skill can shadow a populated library of the same name.
            if skill.library.is_none() && names.contains(&name) {
                if let Some(other) = dirs.shadowed_library(&name) {
                    delivery
                        .warnings
                        .push(delivered_collision(skill.side(names), other));
                }
            }
            delivery.sources.push(skill.side(names));
            delivery.overlays.push(OverlaySpec {
                host_path: skill.source,
                container_path: format!("{destination}/{name}").into(),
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
        if let Some(definition) = definition {
            Self::check_skill_delivery(
                definition,
                agent,
                &SkillDeliveryCheck {
                    names,
                    project: true,
                    delivers_files: false,
                    bulk_requested: false,
                },
            )?;
        }
        let resolved = dirs
            .resolve(include_all, names)
            .map_err(EngineError::Data)?;
        let bulk_requested = include_all
            && resolved
                .origins
                .values()
                .any(|side| side.source != SkillSourceKind::SelectedSetup);
        if let Some(definition) = definition {
            Self::check_skill_delivery(
                definition,
                agent,
                &SkillDeliveryCheck {
                    names,
                    project: true,
                    delivers_files: !resolved.files.is_empty(),
                    bulk_requested,
                },
            )?;
        }
        let mut delivery = SkillDelivery {
            warnings: resolved.warnings,
            sources: resolved.origins.into_values().collect(),
            ..Default::default()
        };
        let Some(rel) = definition.and_then(|def| def.skills_mount.as_deref()) else {
            // A named skill always resolves (or failed above). `skill(*)`
            // is refused only when it actually requested something to
            // deliver; with no global skills it has nothing to deliver.
            let requested = !names.is_empty() || bulk_requested;
            if requested {
                return Err(EngineError::SkillDeliveryUnsupported {
                    agent: agent.to_string(),
                    requested: names.to_vec(),
                });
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
        if resolved.files.is_empty() {
            return Ok(delivery);
        }
        validate_native_skill_path(rel)?;
        let container_home = container_home_override
            .clone()
            .unwrap_or_else(|| crate::engine::container::DEFAULT_CONTAINER_HOME.into());
        let staging_root = self.snapshot().temp_dir();
        let mut builder = tempfile::Builder::new();
        builder.prefix("awman-skills-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let tmp = builder
            .tempdir_in(&*staging_root)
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
            // Host Path::join would insert a backslash on Windows.
            container_path: format!("{}/{rel}", container_home.trim_end_matches('/')).into(),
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
/// Only an actual same-named skill (`<native>/<name>/SKILL.md`) collides; an
/// empty or helper-only child directory with that name is not a skill.
pub(super) fn host_skill_warnings(
    env: &crate::data::config::env::EnvSnapshot,
    definition: &AgentDefinition,
    agent: &AgentName,
    sources: &[SkillSide],
) -> Vec<SkillWarning> {
    use crate::data::fs::skill_dirs::host_skill_present;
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
                if !source.is_source_at(&home.join(&relative))
                    && host_skill_present(&home, &relative)
                {
                    warnings.push(SkillWarning::collision(
                        SkillWarningKind::AgentSettingsReplaced,
                        source.clone(),
                        SkillSide {
                            skills: vec![name.clone()],
                            path: home.join(relative),
                            source: SkillSourceKind::AgentSettings {
                                agent: agent.to_string(),
                            },
                        },
                        SkillOutcome::SubjectWins,
                        match &source.source {
                            SkillSourceKind::Overlay { reference } => {
                                SkillResolution::ChangeSkillOverlay {
                                    reference: reference.clone(),
                                }
                            }
                            _ => SkillResolution::RenameOrRemoveSkill,
                        },
                    ));
                }
            }
        }
    }
    warnings
}

#[cfg(test)]
mod delivery_check_tests {
    use super::*;

    #[test]
    fn destination_geometry_depends_on_real_delivery_and_session_kind() {
        let mut def = crate::engine::agent::first_party::first_party("codex").unwrap();
        def.settings_mount = SettingsMount::Direct(".pi/agent".into());
        def.extra_settings_mounts.clear();
        let agent = AgentName::new("pi").unwrap();
        for skills in [
            ".pi/agent",
            ".pi",
            ".pi/agent/skills",
            ".other",
            ".pi/agent-extra",
        ] {
            def.skills_mount = Some(skills.into());
            for project in [false, true] {
                for delivers_files in [false, true] {
                    let check = SkillDeliveryCheck {
                        names: &[],
                        project,
                        delivers_files,
                        bulk_requested: false,
                    };
                    let result = OverlayEngine::check_skill_delivery(&def, &agent, &check);
                    let conflict =
                        project && delivers_files && [".pi/agent", ".pi"].contains(&skills);
                    assert_eq!(
                        result.is_err(),
                        conflict,
                        "{skills}, project={project}, delivers={delivers_files}"
                    );
                    if let Err(error) = result {
                        let relation = if skills == ".pi" { "contains" } else { "is" };
                        assert_eq!(error.to_string(), format!("skill_destination_conflict: agent 'pi' delivers skills to ~/{skills} (settings.skills_dir), which {relation} its settings directory ~/.pi/agent (settings.host_dir); read-only skills would hide the writable settings. Set settings.skills_dir to a separate directory, or to one nested inside the settings directory (for example \".pi/agent/skills\")."));
                        assert_eq!(
                            (error.code(), error.stage(), error.exit_code()),
                            ("skill_destination_conflict", "preflight", 2)
                        );
                    }
                }
            }
        }
        def.settings_mount = SettingsMount::None;
        def.extra_settings_mounts.clear();
        def.skills_mount = Some(".pi".into());
        assert!(OverlayEngine::check_skill_delivery(
            &def,
            &agent,
            &SkillDeliveryCheck {
                names: &[],
                project: true,
                delivers_files: true,
                bulk_requested: false
            }
        )
        .is_ok());
        def.settings_mount = SettingsMount::Direct(".other".into());
        def.extra_settings_mounts.push(".pi/agent".into());
        assert!(matches!(
            OverlayEngine::check_skill_delivery(
                &def,
                &agent,
                &SkillDeliveryCheck {
                    names: &[],
                    project: true,
                    delivers_files: true,
                    bulk_requested: false
                }
            ),
            Err(EngineError::SkillDestinationConflict { .. })
        ));
    }

    #[test]
    fn explicit_names_and_non_setup_bulk_need_a_destination() {
        let mut def = crate::engine::agent::first_party::first_party("codex").unwrap();
        def.skills_mount = None;
        let agent = AgentName::new("pi").unwrap();
        for project in [false, true] {
            for names in [vec!["guide".into()], vec!["guide".into(), "lib/x".into()]] {
                let error = OverlayEngine::check_skill_delivery(
                    &def,
                    &agent,
                    &SkillDeliveryCheck {
                        names: &names,
                        project,
                        delivers_files: false,
                        bulk_requested: false,
                    },
                )
                .unwrap_err();
                let requested = names
                    .iter()
                    .map(|name| format!("skill({name})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                assert_eq!(error.to_string(), format!("skill_delivery_unsupported: agent 'pi' cannot receive {requested}: its definition sets no settings.skills_dir. Remove the overlay, or set settings.skills_dir in the agent definition."));
                assert_eq!(
                    (error.code(), error.stage(), error.exit_code()),
                    ("skill_delivery_unsupported", "preflight", 2)
                );
            }
            for bulk_requested in [false, true] {
                let check = SkillDeliveryCheck {
                    names: &[],
                    project,
                    delivers_files: true,
                    bulk_requested,
                };
                let result = OverlayEngine::check_skill_delivery(&def, &agent, &check);
                assert_eq!(result.is_err(), project && bulk_requested);
                if let Err(error) = result {
                    assert!(error.to_string().contains("cannot receive skill(*)"));
                }
            }
        }
    }

    #[test]
    fn a_rejected_build_releases_its_pending_carrier() {
        let sandbox = awman_test_support::TestSandbox::new();
        let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(sandbox.home()));
        let dir = awman_test_support::sandbox::private_tempdir("carrier-", &sandbox.tmp());
        let path = dir.path().to_path_buf();
        std::fs::write(path.join("SKILL.md"), "guide").unwrap();
        engine.skill_carriers.lock().unwrap().insert(
            path.clone(),
            crate::engine::container::options::MountGuard::new_dir(dir),
        );
        let reject = || -> Result<(), EngineError> {
            let _pending = PendingSkillCarriers {
                engine: &engine,
                paths: vec![path.clone()],
            };
            Err(EngineError::Config("late refusal".into()))
        };
        assert!(reject().is_err());
        assert_eq!(engine.pending_skill_carriers(), 0);
        assert!(!path.exists());
    }
}

#[cfg(test)]
mod carrier_staging_tests {
    use super::*;

    #[test]
    fn empty_setup_stages_nothing_and_late_failure_releases_a_real_carrier() {
        let sandbox = awman_test_support::TestSandbox::for_test(awman_test_support::TestCase::component(
            "engine::overlay::skills::carrier_staging_tests::empty_setup_stages_nothing_and_late_failure_releases_a_real_carrier",
        ));
        let env = crate::data::config::env::EnvSnapshot::with_overrides([
            ("HOME", sandbox.home().to_string_lossy().into_owned()),
            (
                "AWMAN_HOME",
                sandbox.awman_home().to_string_lossy().into_owned(),
            ),
            ("TMPDIR", sandbox.tmp().to_string_lossy().into_owned()),
        ]);
        let root = sandbox.work();
        let skill_dir = root.join(".agents/skills");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_setup_root(
            &env,
            &crate::data::project::SetupRoot::Repo {
                root: root.to_path_buf(),
            },
        )
        .unwrap();
        let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(sandbox.home()))
            .with_env(env);
        let mut def = crate::engine::agent::first_party::first_party("codex").unwrap();
        def.settings_mount = SettingsMount::Direct(".pi/agent".into());
        def.skills_mount = Some(".pi/agent".into());
        let agent = AgentName::new("pi").unwrap();
        let empty = engine
            .resolved_skill_overlays(&dirs, Some(&def), &agent, false, &[], &None)
            .unwrap();
        assert!(empty.overlays.is_empty());
        assert_eq!(engine.pending_skill_carriers(), 0);
        std::fs::create_dir_all(skill_dir.join("guide")).unwrap();
        std::fs::write(skill_dir.join("guide/SKILL.md"), "guide").unwrap();
        assert!(matches!(
            engine.resolved_skill_overlays(&dirs, Some(&def), &agent, false, &[], &None),
            Err(EngineError::SkillDestinationConflict { .. })
        ));
        assert_eq!(engine.pending_skill_carriers(), 0);
        def.skills_mount = Some(".pi/agent/skills".into());
        let delivery = engine
            .resolved_skill_overlays(&dirs, Some(&def), &agent, false, &[], &None)
            .unwrap();
        let carrier = delivery.overlays[0].host_path.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&carrier).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert_eq!(engine.pending_skill_carriers(), 1);
        let fail = || -> Result<(), EngineError> {
            let _pending = PendingSkillCarriers {
                engine: &engine,
                paths: vec![carrier.clone()],
            };
            let mut mounts = HashMap::new();
            mounts.insert(
                "collision".into(),
                OverlaySpec {
                    host_path: root.to_path_buf(),
                    container_path: delivery.overlays[0].container_path.clone(),
                    permission: OverlayPermission::ReadWrite,
                },
            );
            engine.prepare_nested_skill_mount(
                &mounts,
                &Default::default(),
                &delivery.overlays[0],
            )?;
            Ok(())
        };
        assert!(fail()
            .unwrap_err()
            .to_string()
            .contains("skill delivery collides with another mount"));
        assert_eq!(engine.pending_skill_carriers(), 0);
        assert!(!carrier.exists());
    }
}

#[cfg(test)]
mod default_delivery_tests {
    use super::*;
    use crate::data::fs::skill_library::{write_library_meta, SkillLibraryMeta};

    fn skill(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    #[test]
    fn a_native_path_pointing_at_the_global_store_is_one_source() {
        let sandbox = awman_test_support::TestSandbox::new();
        let env = crate::data::config::env::EnvSnapshot::with_overrides([
            ("HOME", sandbox.home().to_string_lossy().into_owned()),
            (
                "AWMAN_HOME",
                sandbox.home().join(".awman").to_string_lossy().into_owned(),
            ),
        ]);
        let dirs = crate::data::fs::skill_dirs::SkillDirs::from_env(&env, None).unwrap();
        skill(&dirs.global_dir().join("tools"), "global");
        let library = dirs.library_dir("tools");
        write_library_meta(
            &library,
            &SkillLibraryMeta {
                source: "fixture".into(),
                owner: "fixture".into(),
                repo: "tools".into(),
                subdir: "skills".into(),
                sparse: true,
            },
        )
        .unwrap();
        std::fs::create_dir_all(library.join("skills/helper")).unwrap();
        let agent = AgentName::new("custom").unwrap();
        let engine = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(sandbox.home()));
        let mut definition = crate::engine::agent::first_party::first_party("codex").unwrap();
        definition.skills_mount = Some(".awman/skills".into());
        let delivery = engine
            .skill_overlays_for_with_env(
                &env,
                Some(&definition),
                &agent,
                false,
                &["tools".into()],
                &None,
            )
            .unwrap();
        assert_eq!(delivery.sources.len(), 1);
        assert_eq!(delivery.overlays.len(), 1);
        assert_eq!(
            delivery.overlays[0].container_path.to_str(),
            Some("/root/.awman/skills/tools")
        );
        assert!(delivery.warnings.is_empty());
        assert!(host_skill_warnings(&env, &definition, &agent, &delivery.sources).is_empty());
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
