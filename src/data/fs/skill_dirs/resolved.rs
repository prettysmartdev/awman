//! One selected setup source, plus explicitly requested global skills.
//!
//! Selected names win over global plain skills, which win over whole libraries.
//! Library skills are delivered under their own name at the agent's native
//! depth; a deterministic winner and a warning settle collisions. No bound-repo
//! search occurs here. Delivery consumes these bytes, never reopens the mutable source.
use super::SkillDirs;
use crate::data::skill_warning::*;
use crate::data::{
    error::DataError,
    fs::{path_guard::TrustedBase, safe_tree::TreeTrust},
};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedSkills {
    /// Native-directory relative names and their verified contents.
    pub files: BTreeMap<PathBuf, Vec<u8>>,
    pub warnings: Vec<SkillWarning>,
    pub origins: BTreeMap<String, SkillSide>,
}
impl ResolvedSkills {
    pub fn names(&self) -> Vec<String> {
        self.files
            .keys()
            .filter(|p| {
                p.components().count() == 2 && p.file_name().is_some_and(|n| n == "SKILL.md")
            })
            .filter_map(|p| {
                p.parent().map(|parent| {
                    parent
                        .components()
                        .map(|part| part.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/")
                })
            })
            .collect()
    }
}
fn bad(path: &Path, reason: impl std::fmt::Display) -> DataError {
    DataError::InvalidPath {
        path: path.into(),
        reason: format!("source refused: {reason}"),
    }
}
fn normal(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|c| matches!(c, Component::Normal(_)))
        && path.to_str().is_some_and(|p| {
            p.split('/')
                .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\\'))
        })
}
/// Shared precedence for both frozen project delivery and Default mounts.
/// Smaller sorts first: selected, exact request, hand-authored, library slug.
pub fn skill_precedence(
    selected: bool,
    exact: bool,
    library: Option<&str>,
) -> (bool, bool, bool, String) {
    (
        !selected,
        !exact,
        library.is_some(),
        library.unwrap_or_default().into(),
    )
}

pub fn delivered_collision(winner: SkillSide, loser: SkillSide) -> SkillWarning {
    let resolution = match (&winner.source, &loser.source) {
        (SkillSourceKind::Overlay { reference }, _)
        | (_, SkillSourceKind::Overlay { reference }) => SkillResolution::ChangeSkillOverlay {
            reference: reference.clone(),
        },
        _ => SkillResolution::RenameOrRemoveSkill,
    };
    SkillWarning::collision(
        SkillWarningKind::DeliveredNameCollision,
        winner,
        loser,
        SkillOutcome::SubjectWins,
        resolution,
    )
}

struct Candidate {
    side: SkillSide,
    rank: (bool, bool, bool, String),
    files: BTreeMap<PathBuf, Vec<u8>>,
}

fn add_candidates(
    candidates: &mut BTreeMap<String, Vec<Candidate>>,
    files: BTreeMap<PathBuf, Vec<u8>>,
    root: &Path,
    library: Option<&str>,
    selected: bool,
    names: &[String],
) {
    let mut groups: BTreeMap<String, BTreeMap<PathBuf, Vec<u8>>> = BTreeMap::new();
    for (path, bytes) in files {
        let name = path
            .components()
            .next()
            .expect("skill path")
            .as_os_str()
            .to_string_lossy()
            .into_owned();
        groups.entry(name).or_default().insert(path, bytes);
    }
    for (name, files) in groups {
        let reference = library.map_or_else(|| name.clone(), |lib| format!("{lib}/{name}"));
        let exact = names.contains(&reference);
        let source = if selected {
            SkillSourceKind::SelectedSetup
        } else if exact {
            SkillSourceKind::Overlay { reference }
        } else if let Some(library) = library {
            SkillSourceKind::Library {
                library: library.into(),
            }
        } else {
            SkillSourceKind::Global
        };
        candidates.entry(name.clone()).or_default().push(Candidate {
            side: SkillSide {
                skills: vec![name.clone()],
                path: root.join(&name),
                source,
            },
            rank: skill_precedence(selected, exact, library),
            files,
        });
    }
}

impl SkillDirs {
    /// One selected setup source plus requested globals, with all collision
    /// winners decided before any files are staged.
    pub fn resolve(
        &self,
        include_all: bool,
        names: &[String],
    ) -> Result<ResolvedSkills, DataError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        if names.len() > MAX_ENTRIES {
            return Err(bad(&self.global_dir(), "too many skill references"));
        }
        for name in names {
            if !normal(Path::new(name))
                || name.chars().any(char::is_control)
                || name.split('/').count() > 2
            {
                return Err(bad(Path::new(name), "invalid skill reference"));
            }
        }
        let mut result = ResolvedSkills {
            warnings: self.selection_warnings.clone(),
            ..Default::default()
        };
        let mut candidates = BTreeMap::new();
        if let Some(root) = self.repo_dir() {
            let mut files = read_tree(
                &root,
                true,
                &TreeTrust::GuestWritable {
                    staging: self.pin_staging()?,
                },
            )?;
            // The reserved store is never delivered. In a guest-writable
            // source its contents still have to pass the safe tree reader.
            files.retain(|path, _| !path.starts_with(".library"));
            retain_skills(&mut files);
            add_candidates(&mut candidates, files, &root, None, true, names);
        }
        let mut global = BTreeMap::new();
        if include_all {
            global = read_tree(&self.global_dir(), true, &TreeTrust::HostOwned)?;
            retain_skills(&mut global);
        } else {
            for name in names.iter().filter(|name| !name.contains('/')) {
                if std::time::Instant::now() > deadline {
                    return Err(bad(&self.global_dir(), "resolution deadline exceeded"));
                }
                let files = read_tree(
                    &self.global_dir().beneath(name),
                    true,
                    &TreeTrust::HostOwned,
                )?;
                if files.contains_key(Path::new("SKILL.md")) {
                    for (relative, bytes) in files {
                        global.insert(PathBuf::from(name).join(relative), bytes);
                    }
                } else if std::fs::symlink_metadata(self.global_dir().join(name)).is_ok() {
                    return Err(bad(
                        &self.global_dir().join(name),
                        "plain skill has no SKILL.md",
                    ));
                }
                if global.len() > MAX_ENTRIES
                    || global.values().map(Vec::len).sum::<usize>() > MAX_BYTES
                {
                    return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
                }
            }
        }
        add_candidates(
            &mut candidates,
            global,
            &self.global_dir(),
            None,
            false,
            names,
        );
        let mut found: std::collections::BTreeSet<String> = candidates.keys().cloned().collect();
        // Only hand-authored globals can shadow an entire library. Skills
        // contributed by other libraries compete by their native names.
        let plain: std::collections::BTreeSet<_> = candidates
            .iter()
            .filter(|(_, group)| {
                group
                    .iter()
                    .any(|c| c.side.source != SkillSourceKind::SelectedSetup)
            })
            .map(|(name, _)| name.clone())
            .collect();
        let mut shadowed = std::collections::BTreeSet::new();
        let mut libraries = if include_all {
            self.list_libraries()
        } else {
            Vec::new()
        };
        for name in names {
            if plain.contains(name) {
                // Do not charge advisory reads of a shadowed library
                // against the delivery deadline.
                shadowed.insert(name.clone());
                continue;
            }
            let lib = name.split('/').next().expect("validated reference");
            if !libraries.iter().any(|known| known == lib)
                && (name.contains('/')
                    || !found.contains(name)
                    || crate::data::fs::skill_library::read_library_meta(&self.library_dir(lib))
                        .is_ok())
            {
                libraries.push(lib.into());
            }
        }
        libraries.sort();
        libraries.dedup();
        if libraries.len() > MAX_ENTRIES {
            return Err(bad(&self.library_root(), "too many libraries"));
        }
        for lib in libraries {
            if std::time::Instant::now() > deadline {
                return Err(bad(&self.library_root(), "resolution deadline exceeded"));
            }
            if !normal(Path::new(&lib)) || lib.contains('/') {
                return Err(bad(Path::new(&lib), "invalid library name"));
            }
            let root = self.library_dir(&lib);
            let prefix = format!("{lib}/");
            let children: Vec<&str> = names
                .iter()
                .filter_map(|n| n.strip_prefix(&prefix))
                .collect();
            let whole_requested = include_all || names.contains(&lib);
            let whole = whole_requested && !plain.contains(&lib);
            if whole_requested && !whole {
                shadowed.insert(lib.clone());
            }
            if !whole && children.is_empty() {
                continue;
            }
            let meta = crate::data::fs::skill_library::read_library_meta(&root)?;
            if !normal(Path::new(&meta.subdir)) {
                return Err(bad(&root, "invalid library subdirectory"));
            }
            let skill_root = root.beneath(&meta.subdir);
            let mut files = read_tree(&skill_root, false, &TreeTrust::HostOwned)?;
            retain_skills(&mut files);
            files.retain(|path, _| {
                let skill = path
                    .components()
                    .next()
                    .expect("skill path")
                    .as_os_str()
                    .to_string_lossy();
                whole || children.contains(&skill.as_ref())
            });
            for path in files.keys().filter(|p| {
                p.components().count() == 2 && p.file_name().is_some_and(|n| n == "SKILL.md")
            }) {
                let skill = path
                    .components()
                    .next()
                    .expect("skill path")
                    .as_os_str()
                    .to_string_lossy();
                found.insert(format!("{lib}/{skill}"));
                found.insert(lib.clone());
            }
            add_candidates(
                &mut candidates,
                files,
                &skill_root,
                Some(&lib),
                false,
                names,
            );
            let entries: usize = candidates
                .values()
                .flatten()
                .map(|candidate| candidate.files.len())
                .sum();
            let bytes: usize = candidates
                .values()
                .flatten()
                .flat_map(|candidate| candidate.files.values())
                .map(Vec::len)
                .sum();
            if entries > MAX_ENTRIES || bytes > MAX_BYTES {
                return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
            }
        }
        for name in names {
            if !found.contains(name) {
                return Err(bad(
                    Path::new(name),
                    "named skill not found in selected setup or global library",
                ));
            }
        }
        for (_, mut group) in candidates {
            group.sort_by(|a, b| {
                a.rank
                    .cmp(&b.rank)
                    .then_with(|| a.side.path.cmp(&b.side.path))
            });
            let winner = group.remove(0);
            let mut seen = std::collections::BTreeSet::from([winner.side.path.clone()]);
            for loser in group {
                if seen.insert(loser.side.path.clone()) {
                    result
                        .warnings
                        .push(delivered_collision(winner.side.clone(), loser.side));
                }
            }
            let name = winner.side.skills[0].clone();
            // Use the final winner, including exact child requests from
            // later libraries. Advisory inspection cannot fail resolution.
            if shadowed.contains(&name) {
                if let Some(other) = self.shadowed_library(&name) {
                    result
                        .warnings
                        .push(delivered_collision(winner.side.clone(), other));
                }
            }
            result.origins.insert(name, winner.side);
            result.files.extend(winner.files);
        }
        if result.files.len() > MAX_ENTRIES
            || result.files.values().map(Vec::len).sum::<usize>() > MAX_BYTES
        {
            return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
        }
        result.warnings.sort();
        result.warnings.dedup();
        Ok(result)
    }
}

#[cfg(test)]
fn merge_selected(
    selected: BTreeMap<PathBuf, Vec<u8>>,
    mut global: BTreeMap<PathBuf, Vec<u8>>,
) -> BTreeMap<PathBuf, Vec<u8>> {
    // Entire selected skill wins, including its supporting files; never mix bodies.
    global.retain(|p, _| {
        !p.components()
            .next()
            .is_some_and(|n| has_name(&selected, &n.as_os_str().to_string_lossy()))
    });
    global.extend(selected);
    global
}
#[cfg(test)]
fn has_name(files: &BTreeMap<PathBuf, Vec<u8>>, name: &str) -> bool {
    files
        .keys()
        .any(|p| p.starts_with(name) && p.file_name().is_some_and(|n| n == "SKILL.md"))
}
fn retain_skills(files: &mut BTreeMap<PathBuf, Vec<u8>>) {
    let roots: Vec<_> = files
        .keys()
        .filter(|p| p.components().count() == 2 && p.file_name().is_some_and(|n| n == "SKILL.md"))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    files.retain(|p, _| roots.iter().any(|r| p.starts_with(r)));
}

/// Read one file beneath a host-owned base (HOME, the skill library): a tree
/// no container can write. Every component is opened with no-follow below the
/// trusted base; the file must be a stable, singly linked regular file the
/// host user owns. Host agents rewrite their config continuously (often by
/// atomic rename), so a read that observes a change is retried a few times
/// before it is refused. `None` when the file does not exist.
#[cfg(unix)]
pub(crate) fn read_host_file(
    base: &TrustedBase,
    relative: &str,
) -> Result<Option<Vec<u8>>, DataError> {
    use crate::data::fs::safe_tree::{platform, read_stable_at, StableReadError, TreeTrust};
    let path = base.join(relative);
    let relative =
        crate::data::context::ContextRelPath::parse(relative).map_err(|e| bad(base, e))?;
    let relative = Path::new(relative.as_str());
    let (Some(parent), Some(name)) = (relative.parent(), relative.file_name()) else {
        return Err(bad(&path, "invalid file name"));
    };
    let dir = match platform::open_host_dir(base, parent) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(bad(&path, e)),
    };
    match read_stable_at(&dir, name, &TreeTrust::HostOwned, MAX_BYTES as u64) {
        Ok(file) => Ok(Some(file.bytes)),
        Err(StableReadError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(bad(&path, e)),
    }
}

/// Read a skill tree as its trust class requires (design.md "Host settings
/// delivery"): a host-owned root beneath the data home opens files directly
/// with bounded rereads; a guest-writable setup root pins each file in an
/// awman-owned staging directory. Managed library clones (`.library`) are a
/// separate source and never part of a tree.
#[cfg(unix)]
fn read_tree(
    root: &Path,
    missing_ok: bool,
    trust: &crate::data::fs::safe_tree::TreeTrust,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, DataError> {
    use crate::data::fs::safe_tree::{platform, read_stable_at, StableReadError};
    use nix::{
        fcntl::{openat, AtFlags, OFlag},
        sys::stat::{fstatat, Mode, SFlag},
    };
    use std::os::unix::ffi::OsStrExt;
    let dir = match platform::context_root(root, false) {
        Ok(dir) => dir,
        Err(e) if missing_ok && e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new())
        }
        Err(e) => return Err(bad(root, e)),
    };
    let mut stack = vec![(dir, PathBuf::new())];
    let mut files = BTreeMap::new();
    let mut bytes_left = MAX_BYTES;
    let mut entries = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while let Some((dir, prefix)) = stack.pop() {
        let listing = nix::dir::Dir::from_fd(nix::unistd::dup(&dir).map_err(|e| bad(root, e))?)
            .map_err(|e| bad(root, e))?;
        for entry in listing {
            let entry = entry.map_err(|e| bad(root, e))?;
            let raw = entry.file_name().to_bytes();
            if raw == b"." || raw == b".." {
                continue;
            }
            entries += 1;
            if entries > MAX_ENTRIES || std::time::Instant::now() > deadline {
                return Err(bad(root, "tree budget exceeded"));
            }
            if matches!(trust, TreeTrust::HostOwned)
                && prefix.as_os_str().is_empty()
                && raw == b".library"
            {
                continue;
            }
            let name = std::ffi::OsStr::from_bytes(raw);
            let path = prefix.join(name);
            let stat =
                fstatat(&dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(|e| bad(root, e))?;
            let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            if kind == SFlag::S_IFDIR {
                let child = openat(
                    &dir,
                    name,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|e| bad(root, e))?;
                stack.push((child, path));
                continue;
            }
            match read_stable_at(&dir, name, trust, bytes_left as u64) {
                Ok(file) => {
                    bytes_left -= file.bytes.len();
                    files.insert(path, file.bytes);
                }
                Err(StableReadError::TooLarge(_)) => {
                    return Err(bad(
                        &root.join(&path),
                        format!("input exceeds the remaining snapshot budget ({bytes_left} bytes)"),
                    ))
                }
                Err(e) => return Err(bad(&root.join(&path), e)),
            }
        }
    }
    Ok(files)
}
#[cfg(not(unix))]
fn read_tree(
    root: &Path,
    missing_ok: bool,
    trust: &crate::data::fs::safe_tree::TreeTrust,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, DataError> {
    // Default's portable reader retains its canonical-prefix checks. Named
    // projects remain capability-refused on Windows before skill delivery.
    match check_portable_path(root) {
        Ok(()) => {}
        Err(DataError::Io { source, .. })
            if missing_ok && source.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(BTreeMap::new())
        }
        Err(e) => return Err(e),
    }
    let mut pending = vec![(root.to_path_buf(), PathBuf::new())];
    let mut files = BTreeMap::new();
    let mut left = MAX_BYTES;
    let mut entries = 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while let Some((dir, prefix)) = pending.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| DataError::io(&dir, e))? {
            let entry = entry.map_err(|e| DataError::io(&dir, e))?;
            entries += 1;
            if entries > MAX_ENTRIES || std::time::Instant::now() > deadline {
                return Err(bad(root, "tree budget exceeded"));
            }
            if matches!(trust, TreeTrust::HostOwned)
                && prefix.as_os_str().is_empty()
                && entry.file_name() == ".library"
            {
                continue;
            }
            let path = entry.path();
            let relative = prefix.join(entry.file_name());
            check_portable_path(&path)?;
            let kind = entry.file_type().map_err(|e| DataError::io(&path, e))?;
            if kind.is_dir() {
                pending.push((path, relative));
            } else if kind.is_file() {
                let bytes = read_portable_file(&dir, &entry.file_name().to_string_lossy())?;
                if bytes.len() > left {
                    return Err(bad(root, "tree budget exceeded"));
                }
                left -= bytes.len();
                files.insert(relative, bytes);
            } else {
                return Err(bad(&path, "symlink or special file"));
            }
        }
    }
    Ok(files)
}
#[cfg(not(unix))]
pub(crate) fn read_host_file(
    base: &TrustedBase,
    relative: &str,
) -> Result<Option<Vec<u8>>, DataError> {
    match std::fs::symlink_metadata(base.join(relative)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => read_portable_file(base, relative).map(Some),
    }
}
#[cfg(not(unix))]
fn read_portable_file(root: &Path, relative: &str) -> Result<Vec<u8>, DataError> {
    use crate::data::{context::ContextRelPath, fs::safe_tree::SafeTree};
    check_portable_path(&root.join(relative))?;
    let relative = ContextRelPath::parse(relative).map_err(|e| bad(root, e))?;
    SafeTree::new(root)
        .read(&relative, MAX_BYTES as u64)
        .map(|(bytes, _)| bytes)
        .map_err(|e| bad(root, e))
}
#[cfg(not(unix))]
fn check_portable_path(path: &Path) -> Result<(), DataError> {
    let mut cursor = PathBuf::new();
    for component in path.components() {
        cursor.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        let meta = std::fs::symlink_metadata(&cursor).map_err(|e| DataError::io(&cursor, e))?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(bad(&cursor, "reparse point"));
            }
        }
        if meta.file_type().is_symlink() {
            return Err(bad(&cursor, "symlink"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selected_skill_replaces_the_entire_global_skill_without_mixing_helpers() {
        let selected = [("guide/SKILL.md".into(), b"selected".to_vec())].into();
        let global = [
            ("guide/SKILL.md".into(), b"global".to_vec()),
            ("guide/helper.txt".into(), b"wrong helper".to_vec()),
            ("other/SKILL.md".into(), b"other".to_vec()),
        ]
        .into();
        let merged = merge_selected(selected, global);
        assert_eq!(merged[Path::new("guide/SKILL.md")], b"selected");
        assert!(!merged.contains_key(Path::new("guide/helper.txt")));
        assert_eq!(merged[Path::new("other/SKILL.md")], b"other");
    }
    #[test]
    fn missing_selected_skills_do_not_invent_a_repository_fallback() {
        assert!(merge_selected(BTreeMap::new(), BTreeMap::new()).is_empty());
        let globals = [("library/guide/SKILL.md".into(), b"explicit global".to_vec())].into();
        assert_eq!(merge_selected(BTreeMap::new(), globals).len(), 1);
    }
}

#[cfg(test)]
mod precedence_tests {
    use super::*;

    #[test]
    fn a_library_child_named_like_another_library_cannot_hide_its_skills() {
        let sandbox = awman_test_support::TestSandbox::new();
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.awman_home().to_string_lossy().into_owned(),
        )]);
        let dirs = SkillDirs::from_env(&env, None).unwrap();
        for lib in ["alpha", "tools"] {
            let root = dirs.library_dir(lib);
            std::fs::create_dir_all(root.join("skills/tools")).unwrap();
            std::fs::write(root.join("skills/tools/SKILL.md"), lib).unwrap();
            std::fs::write(
                root.join(".awman.json"),
                r#"{"source":"fixture","owner":"fixture","repo":"lib"}"#,
            )
            .unwrap();
        }
        let extra = dirs.library_dir("tools").join("skills/extra");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(extra.join("SKILL.md"), "extra").unwrap();
        for (bulk, names) in [
            (true, vec![]),
            (false, vec!["tools".into(), "alpha".into()]),
        ] {
            let resolved = dirs.resolve(bulk, &names).unwrap();
            assert_eq!(resolved.files[Path::new("tools/SKILL.md")], b"alpha");
            assert_eq!(resolved.files[Path::new("extra/SKILL.md")], b"extra");
            assert_eq!(resolved.warnings.len(), 1);
            assert_eq!(
                resolved.warnings[0].other.as_ref().unwrap().skills,
                ["tools"]
            );
        }
        // An exact library child can beat a bulk plain global that
        // shadows the whole tools library. Only one winner is reported.
        let plain = dirs.global_dir().join("tools");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("SKILL.md"), "plain").unwrap();
        let resolved = dirs.resolve(true, &["alpha/tools".into()]).unwrap();
        assert_eq!(resolved.warnings.len(), 2);
        assert!(resolved
            .warnings
            .iter()
            .all(|warning| warning.subject == resolved.origins["tools"]));
        assert_eq!(resolved.files[Path::new("tools/SKILL.md")], b"alpha");
    }

    #[test]
    fn an_empty_or_unmanaged_library_folder_is_not_a_shadowed_library() {
        let sandbox = awman_test_support::TestSandbox::new();
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.awman_home().to_string_lossy().into_owned(),
        )]);
        let dirs = SkillDirs::from_env(&env, None).unwrap();
        let plain = dirs.global_dir().join("tools");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("SKILL.md"), "global").unwrap();
        let root = dirs.library_dir("tools");
        std::fs::create_dir_all(root.join("skills/helper")).unwrap();
        let resolve = || dirs.resolve(false, &["tools".into()]).unwrap();
        assert!(resolve().warnings.is_empty());
        std::fs::write(
            root.join(".awman.json"),
            r#"{"source":"fixture","owner":"fixture","repo":"tools"}"#,
        )
        .unwrap();
        std::fs::write(root.join("skills/helper/notes"), "helper").unwrap();
        assert!(resolve().warnings.is_empty());
        std::fs::write(root.join("skills/helper/SKILL.md"), "body").unwrap();
        assert_eq!(resolve().warnings.len(), 1);
    }

    #[test]
    fn selected_then_exact_then_plain_then_library_slug_decides() {
        assert!(skill_precedence(true, false, None) < skill_precedence(false, true, None));
        assert!(skill_precedence(false, true, Some("z")) < skill_precedence(false, false, None));
        assert!(skill_precedence(false, false, None) < skill_precedence(false, false, Some("a")));
        assert!(
            skill_precedence(false, false, Some("a")) < skill_precedence(false, false, Some("z"))
        );
    }

    #[test]
    fn resolver_warns_and_replaces_entire_losing_subtrees() {
        use crate::data::fs::skill_library::{write_library_meta, SkillLibraryMeta};
        let sandbox = awman_test_support::TestSandbox::new();
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.awman_home().to_string_lossy().into_owned(),
        )]);
        let dirs = SkillDirs::from_env(&env, None).unwrap();
        for library in ["a", "z"] {
            let root = dirs.library_dir(library);
            let skill = root.join("skills/review");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), library).unwrap();
            std::fs::write(skill.join(format!("{library}.txt")), library).unwrap();
            write_library_meta(
                &root,
                &SkillLibraryMeta {
                    source: "https://example.com/o/r".into(),
                    owner: "o".into(),
                    repo: "r".into(),
                    subdir: "skills".into(),
                    sparse: true,
                },
            )
            .unwrap();
        }
        let bulk = dirs.resolve(true, &[]).unwrap();
        assert_eq!(bulk.files[Path::new("review/SKILL.md")], b"a");
        assert!(!bulk.files.contains_key(Path::new("review/z.txt")));
        assert_eq!(bulk.warnings.len(), 1);
        assert_eq!(
            bulk.warnings[0].kind,
            SkillWarningKind::DeliveredNameCollision
        );
        assert_eq!(bulk.warnings[0].outcome, SkillOutcome::SubjectWins);
        let explicit = dirs.resolve(true, &["z/review".into()]).unwrap();
        assert_eq!(explicit.files[Path::new("review/SKILL.md")], b"z");
        assert_eq!(explicit.warnings.len(), 1);
        let plain = dirs.global_dir().join("review");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("SKILL.md"), "plain").unwrap();
        let bulk = dirs.resolve(true, &[]).unwrap();
        assert_eq!(bulk.files[Path::new("review/SKILL.md")], b"plain");
        assert_eq!(bulk.warnings.len(), 2);
        let exact_library = dirs.resolve(true, &["z/review".into()]).unwrap();
        assert_eq!(exact_library.files[Path::new("review/SKILL.md")], b"z");
        let exact_plain = dirs.resolve(true, &["review".into()]).unwrap();
        assert_eq!(exact_plain.files[Path::new("review/SKILL.md")], b"plain");
        let duplicate = dirs
            .resolve(false, &["a/review".into(), "a/review".into()])
            .unwrap();
        assert!(duplicate.warnings.is_empty());
        let selected = sandbox.work().join(".agents/skills/review");
        std::fs::create_dir_all(&selected).unwrap();
        std::fs::write(selected.join("SKILL.md"), "selected").unwrap();
        let dirs = SkillDirs::from_setup_root(
            &env,
            &crate::data::project::SetupRoot::Repo {
                root: sandbox.work(),
            },
        )
        .unwrap();
        let resolved = dirs.resolve(true, &["z/review".into()]).unwrap();
        assert_eq!(resolved.files[Path::new("review/SKILL.md")], b"selected");
        assert!(!resolved.files.contains_key(Path::new("review/a.txt")));
        assert!(!resolved.files.contains_key(Path::new("review/z.txt")));
        assert_eq!(resolved.warnings.len(), 3);
        assert!(resolved
            .warnings
            .iter()
            .all(|w| w.subject.source == SkillSourceKind::SelectedSetup));
        let plain = dirs.global_dir().join("a");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("SKILL.md"), "plain a").unwrap();
        let ambiguity = dirs.resolve(false, &["a".into()]).unwrap();
        assert_eq!(ambiguity.files[Path::new("a/SKILL.md")], b"plain a");
        assert_eq!(ambiguity.warnings.len(), 1);
        assert!(ambiguity.warnings[0].text().contains("skill(a/SKILL)"));
        let child = dirs.resolve(false, &["a/review".into()]).unwrap();
        assert!(child.files.contains_key(Path::new("review/SKILL.md")));
        assert_eq!(child.warnings.len(), 1);
    }
}
