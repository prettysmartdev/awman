//! One selected setup source, plus explicitly requested global skills.
//!
//! Selected names win over global plain skills, which win over whole libraries.
//! Library children retain their `library/skill` namespace. No bound-repo search
//! occurs here. Delivery consumes these bytes, never reopens the mutable source.
use super::SkillDirs;
use crate::data::{error::DataError, fs::skill_library::SkillLibraryMeta};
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
            selected = read_tree(&dir, true)?;
            retain_skills(&mut selected);
        }
        let mut global = BTreeMap::new();
        if include_all || !names.is_empty() {
            if include_all {
                global = read_tree(&self.global_dir(), true)?;
                retain_skills(&mut global);
            } else {
                for name in names
                    .iter()
                    .filter(|name| !name.contains('/') && !has_name(&selected, name))
                {
                    if std::time::Instant::now() > deadline {
                        return Err(bad(&self.global_dir(), "resolution deadline exceeded"));
                    }
                    let files = read_tree(&self.global_dir().join(name), true)?;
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
            for lib in libraries {
                if std::time::Instant::now() > deadline {
                    return Err(bad(&self.library_root(), "resolution deadline exceeded"));
                }
                if !normal(Path::new(&lib)) || lib.contains('/') {
                    return Err(bad(Path::new(&lib), "invalid library name"));
                }
                if !include_all
                    && !names
                        .iter()
                        .any(|n| n == &lib || n.starts_with(&format!("{lib}/")))
                {
                    continue;
                }
                if has_name(&selected, &lib)
                    || (has_name(&global, &lib)
                        && !names.iter().any(|n| n.starts_with(&format!("{lib}/"))))
                {
                    continue;
                }
                let root = self.library_dir(&lib);
                let meta_files = read_file(&root, ".awman.json")?;
                let meta: SkillLibraryMeta =
                    serde_json::from_slice(&meta_files).map_err(|e| bad(&root, e))?;
                if meta.subdir.is_empty()
                    || !Path::new(&meta.subdir)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_)))
                {
                    return Err(bad(&root, "invalid library subdirectory"));
                }
                let mut files = read_tree(&root.join(&meta.subdir), false)?;
                retain_skills(&mut files);
                for (path, bytes) in files {
                    global.insert(PathBuf::from(&lib).join(path), bytes);
                }
                if global.len() > MAX_ENTRIES
                    || global.values().map(Vec::len).sum::<usize>() > MAX_BYTES
                {
                    return Err(bad(&self.global_dir(), "resolved set exceeds size limit"));
                }
            }
        }
        if !include_all {
            for name in names {
                if !has_name(&selected, name) && !has_name(&global, name) {
                    return Err(bad(
                        Path::new(name),
                        "named skill not found in selected setup or global library",
                    ));
                }
            }
            global.retain(|p, _| names.iter().any(|n| p.starts_with(n)));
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

/// Read one file beneath a host-owned root (HOME, the skill library): a tree
/// no container can write. The file must be a stable, singly linked regular
/// file. Host agents rewrite their config continuously (often by atomic
/// rename), so a read that observes a change is retried a few times before
/// it is refused.
#[cfg(unix)]
pub(crate) fn read_file(root: &Path, relative: &str) -> Result<Vec<u8>, DataError> {
    use crate::data::context::ContextRelPath;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let relative = ContextRelPath::parse(relative).map_err(|e| bad(root, e))?;
    let path = root.join(relative.as_str());
    let segments: Vec<&str> = relative.as_str().split('/').collect();
    for _ in 0..crate::data::fs::safe_tree::HOST_READ_ATTEMPTS {
        let mut file = crate::data::fs::safe_tree::platform::open_host_file(root, &segments)
            .map_err(|e| bad(&path, e))?;
        let before = file.metadata().map_err(|e| bad(&path, e))?;
        if before.nlink() != 1 {
            return Err(bad(&path, "multiply linked input"));
        }
        if before.len() > MAX_BYTES as u64 {
            return Err(bad(&path, "input exceeds the snapshot byte limit"));
        }
        let mut bytes = Vec::new();
        file.by_ref()
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| bad(&path, e))?;
        let after = file.metadata().map_err(|e| bad(&path, e))?;
        let stable = bytes.len() as u64 == before.len()
            && before.len() == after.len()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
            && after.nlink() == 1;
        if stable {
            return Ok(bytes);
        }
    }
    Err(bad(&path, "input kept changing while reading"))
}

pub(crate) fn read_tree(
    root: &Path,
    missing_ok: bool,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, DataError> {
    read_tree_selected(root, missing_ok, &|_| true)
}

/// Apply selection before inspecting or opening an entry. Settings carriers
/// use this to exclude runtime state and the separately delivered skills.
#[cfg(unix)]
pub(crate) fn read_tree_selected(
    root: &Path,
    missing_ok: bool,
    include: &dyn Fn(&Path) -> bool,
) -> Result<BTreeMap<PathBuf, Vec<u8>>, DataError> {
    use nix::{
        fcntl::{openat, AtFlags, OFlag},
        sys::stat::{fstatat, Mode, SFlag},
    };
    use std::{
        io::Read,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
    };
    let dir = match crate::data::fs::safe_tree::platform::context_root(root, false) {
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
            // Managed clones and hidden metadata are separate sources, never copied.
            if prefix.as_os_str().is_empty() && raw == b".library" {
                continue;
            }
            let name = std::ffi::OsStr::from_bytes(raw);
            let path = prefix.join(name);
            if !include(&path) {
                continue;
            }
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
            } else if kind == SFlag::S_IFREG {
                // The shared regular-file opener pins before opening (O_PATH
                // on Linux), so a race cannot invoke a device's open handler.
                // Compare against this walk's held-directory stat as well.
                let relative = path
                    .to_str()
                    .ok_or_else(|| bad(root, "non UTF-8 skill path"))?;
                let segments: Vec<_> = relative.split('/').collect();
                let mut file = crate::data::fs::safe_tree::platform::open_context(root, &segments)
                    .map_err(|e| bad(root, e))?;
                let before = file.metadata().map_err(|e| bad(root, e))?;
                // libc's device/inode integer widths differ across Unix hosts.
                #[allow(clippy::unnecessary_cast)]
                let same_identity =
                    before.ino() == stat.st_ino as u64 && before.dev() == stat.st_dev as u64;
                if !before.is_file() || before.nlink() != 1 || !same_identity {
                    return Err(bad(
                        &root.join(&path),
                        "input is not a stable, singly linked regular file",
                    ));
                }
                if before.len() > bytes_left as u64 {
                    return Err(bad(
                        &root.join(&path),
                        format!("input exceeds the remaining snapshot budget ({bytes_left} bytes)"),
                    ));
                }
                let mut bytes = Vec::new();
                file.by_ref()
                    .take(bytes_left as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| bad(root, e))?;
                let after = file.metadata().map_err(|e| bad(root, e))?;
                if bytes.len() > bytes_left
                    || bytes.len() as u64 != before.len()
                    || before.len() != after.len()
                    || before.mtime_nsec() != after.mtime_nsec()
                    || before.mtime() != after.mtime()
                    || before.ctime() != after.ctime()
                    || before.ctime_nsec() != after.ctime_nsec()
                    || after.nlink() != 1
                {
                    return Err(bad(&root.join(&path), "input changed while reading"));
                }
                bytes_left -= bytes.len();
                files.insert(path, bytes);
            } else {
                return Err(bad(&root.join(path), "symlink or special file"));
            }
        }
    }
    Ok(files)
}
#[cfg(not(unix))]
pub(crate) fn read_tree_selected(
    root: &Path,
    missing_ok: bool,
    include: &dyn Fn(&Path) -> bool,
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
            if !include(&relative) {
                continue;
            }
            check_portable_path(&path)?;
            let kind = entry.file_type().map_err(|e| DataError::io(&path, e))?;
            if kind.is_dir() {
                pending.push((path, relative));
            } else if kind.is_file() {
                let bytes = read_file(&dir, &entry.file_name().to_string_lossy())?;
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
pub(crate) fn read_file(root: &Path, relative: &str) -> Result<Vec<u8>, DataError> {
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
