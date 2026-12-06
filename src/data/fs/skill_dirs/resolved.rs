//! One selected setup source, plus explicitly requested global skills.
//!
//! Selected names win over global plain skills, which win over whole libraries.
//! Library skills are delivered under their own name at the agent's native
//! depth; two different global skills with one name are refused. No bound-repo
//! search occurs here. Delivery consumes these bytes, never reopens the mutable source.
use super::SkillDirs;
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
}
impl ResolvedSkills {
    pub fn names(&self) -> Vec<String> {
        self.files
            .keys()
            .filter(|p| p.file_name().is_some_and(|n| n == "SKILL.md"))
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
impl SkillDirs {
    /// Resolve selected skills automatically; global skills only when requested.
    /// A missing selected directory is empty, never a grant to a sibling repo.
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
            if !normal(Path::new(name)) || name.split('/').count() > 2 {
                return Err(bad(Path::new(name), "invalid skill reference"));
            }
        }
        let mut selected = BTreeMap::new();
        if let Some(dir) = self.repo_dir() {
            let trust = TreeTrust::GuestWritable {
                staging: self.pin_staging()?,
            };
            selected = read_tree(&dir, true, &trust)?;
            retain_skills(&mut selected);
        }
        let mut global = BTreeMap::new();
        if include_all || !names.is_empty() {
            if include_all {
                global = read_tree(&self.global_dir(), true, &TreeTrust::HostOwned)?;
                retain_skills(&mut global);
            } else {
                for name in names
                    .iter()
                    .filter(|name| !name.contains('/') && !has_name(&selected, name))
                {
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
                        if global.len() > MAX_ENTRIES
                            || global.values().map(Vec::len).sum::<usize>() > MAX_BYTES
                        {
                            return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
                        }
                    } else if std::fs::symlink_metadata(self.global_dir().join(name)).is_ok() {
                        return Err(bad(
                            &self.global_dir().join(name),
                            "plain skill has no SKILL.md",
                        ));
                    }
                }
            }
            let mut libraries = if include_all {
                self.list_libraries()
            } else {
                Vec::new()
            };
            if libraries.len() > MAX_ENTRIES {
                return Err(bad(&self.library_root(), "too many libraries"));
            }
            // Explicit references also surface malformed/missing library metadata.
            for name in names {
                if let Some((lib, _)) = name.split_once('/') {
                    if !libraries.iter().any(|l| l == lib) {
                        libraries.push(lib.into());
                    }
                } else if !has_name(&selected, name)
                    && !has_name(&global, name)
                    && !libraries.contains(name)
                {
                    libraries.push(name.clone());
                }
            }
            // Library skills land at the native depth under their own name
            // (`<skill>/SKILL.md`), where every agent discovers them. Flat
            // name -> the `library/skill` reference that supplied it.
            let mut from_libraries = BTreeMap::new();
            let mut origins: BTreeMap<String, String> = BTreeMap::new();
            for lib in libraries {
                if std::time::Instant::now() > deadline {
                    return Err(bad(&self.library_root(), "resolution deadline exceeded"));
                }
                if !normal(Path::new(&lib)) || lib.contains('/') {
                    return Err(bad(Path::new(&lib), "invalid library name"));
                }
                let prefix = format!("{lib}/");
                let children: Vec<&str> = names
                    .iter()
                    .filter_map(|n| n.strip_prefix(&prefix))
                    .collect();
                // A selected or plain global skill of the same name wins over
                // the whole library; an explicit `library/skill` still reaches it.
                let shadowed =
                    has_name(&selected, &lib) || (has_name(&global, &lib) && children.is_empty());
                let whole = !shadowed && (include_all || names.contains(&lib));
                if shadowed || (!whole && children.is_empty()) {
                    continue;
                }
                let root = self.library_dir(&lib);
                let meta = crate::data::fs::skill_library::read_library_meta(&root)?;
                if meta.subdir.is_empty()
                    || !Path::new(&meta.subdir)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_)))
                {
                    return Err(bad(&root, "invalid library subdirectory"));
                }
                let mut files =
                    read_tree(&root.beneath(&meta.subdir), false, &TreeTrust::HostOwned)?;
                retain_skills(&mut files);
                for (path, bytes) in files {
                    let Some(skill) = path
                        .components()
                        .next()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    else {
                        continue;
                    };
                    if !whole && !children.contains(&skill.as_str()) {
                        continue;
                    }
                    let reference = format!("{lib}/{skill}");
                    if has_name(&global, &skill) {
                        return Err(collision(&skill, &skill, &reference));
                    }
                    match origins.get(&skill) {
                        Some(other) if *other != reference => {
                            return Err(collision(&skill, other, &reference));
                        }
                        Some(_) => {}
                        None => {
                            origins.insert(skill, reference);
                        }
                    }
                    from_libraries.insert(path, bytes);
                }
                if from_libraries.len() > MAX_ENTRIES
                    || from_libraries.values().map(Vec::len).sum::<usize>() > MAX_BYTES
                {
                    return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
                }
            }
            if !include_all {
                for name in names {
                    let found = has_name(&selected, name)
                        || has_name(&global, name)
                        || origins.values().any(|reference| {
                            reference == name || reference.starts_with(&format!("{name}/"))
                        });
                    if !found {
                        return Err(bad(
                            Path::new(name),
                            "named skill not found in selected setup or global library",
                        ));
                    }
                }
            }
            global.extend(from_libraries);
        }
        let global = merge_selected(selected, global);
        if global.len() > MAX_ENTRIES || global.values().map(Vec::len).sum::<usize>() > MAX_BYTES {
            return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
        }
        Ok(ResolvedSkills { files: global })
    }
}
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
fn collision(skill: &str, first: &str, second: &str) -> DataError {
    bad(
        Path::new(skill),
        format!(
            "skill name collision: '{skill}' is delivered by both skill({first}) and \
             skill({second}); an agent sees one skill per name, so request only one of them"
        ),
    )
}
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
            if prefix.as_os_str().is_empty() && raw == b".library" {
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
    _trust: &crate::data::fs::safe_tree::TreeTrust,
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
            if prefix.as_os_str().is_empty() && entry.file_name() == ".library" {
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
