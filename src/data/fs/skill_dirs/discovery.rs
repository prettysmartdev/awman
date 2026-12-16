//! No-follow setup selection and best-effort discovery inventory.
use super::repository_discovery_paths;
use crate::data::{project::SetupRoot, skill_warning::*};
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct SetupSelection {
    pub selected: Option<PathBuf>,
    /// Authoring uses the first candidate when none exists yet.
    pub authoring: PathBuf,
    pub warnings: Vec<SkillWarning>,
}

pub struct SetupSelectionInput<'a> {
    pub setup_root: &'a SetupRoot,
    pub setup_dir: Option<&'a str>,
    pub repo_skill_discovery: Option<&'a [String]>,
    pub repo_label: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirectoryState {
    Missing,
    Directory,
    NotDirectory,
    Unreadable,
}

#[cfg(unix)]
fn open_directory(root: &Path, relative: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use crate::data::fs::safe_tree::platform;
    let mut dir = platform::context_root(root, false)?;
    for component in relative.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        dir = platform::open_dir_at(&dir, component.as_os_str())?;
    }
    Ok(dir)
}

fn directory_state(root: &Path, relative: &Path) -> DirectoryState {
    #[cfg(unix)]
    let result = open_directory(root, relative).map(|_| ());
    #[cfg(not(unix))]
    let result = (|| {
        let mut cursor = root.to_path_buf();
        for part in relative.components() {
            if !matches!(part, std::path::Component::Normal(_)) {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            }
            cursor.push(part);
            let meta = std::fs::symlink_metadata(&cursor)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
                }
            }
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => DirectoryState::Directory,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DirectoryState::Missing,
        Err(e) if not_directory(&e) => DirectoryState::NotDirectory,
        Err(_) => DirectoryState::Unreadable,
    }
}

fn not_directory(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    if error.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32) {
        return true;
    }
    matches!(
        error.kind(),
        std::io::ErrorKind::NotADirectory | std::io::ErrorKind::InvalidInput
    )
}

/// Keep verified names even if a later entry fails or exceeds the budget.
#[derive(Default)]
struct Inventory {
    names: Vec<String>,
    incomplete: bool,
}

fn skill_names(root: &Path, relative: &Path, limit: usize) -> Inventory {
    let mut inventory = Inventory::default();
    if scan_names(root, relative, limit, &mut inventory).is_none() {
        inventory.incomplete = true;
    }
    inventory.names.sort();
    inventory
}

#[cfg(unix)]
fn scan_names(root: &Path, relative: &Path, limit: usize, inventory: &mut Inventory) -> Option<()> {
    use crate::data::fs::safe_tree::platform;
    use nix::{
        fcntl::AtFlags,
        sys::stat::{fstatat, SFlag},
    };
    use std::os::unix::ffi::OsStrExt;
    let dir = open_directory(root, relative).ok()?;
    let listing = nix::dir::Dir::from_fd(nix::unistd::dup(&dir).ok()?).ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    let mut remaining = limit;
    for entry in listing {
        let entry = entry.ok()?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        remaining = remaining.checked_sub(1)?;
        if std::time::Instant::now() > deadline {
            return None;
        }
        let child = match platform::open_dir_at(&dir, name) {
            Ok(child) => child,
            Err(error) => {
                inventory.incomplete |= !not_directory(&error);
                continue;
            }
        };
        match fstatat(&child, "SKILL.md", AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat)
                if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG =>
            {
                if let Some(text) = name.to_str() {
                    inventory.names.push(text.into());
                } else {
                    inventory.incomplete = true;
                }
            }
            Err(error) if error != nix::errno::Errno::ENOENT => inventory.incomplete = true,
            _ => {}
        }
    }
    Some(())
}

#[cfg(not(unix))]
fn scan_names(root: &Path, relative: &Path, limit: usize, inventory: &mut Inventory) -> Option<()> {
    if directory_state(root, relative) != DirectoryState::Directory {
        return None;
    }
    for (count, entry) in std::fs::read_dir(root.join(relative)).ok()?.enumerate() {
        if count >= limit {
            return None;
        }
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        match std::fs::symlink_metadata(entry.path().join("SKILL.md")) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
                inventory.names.push(entry.file_name().to_str()?.into());
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                inventory.incomplete = true
            }
            _ => {}
        }
    }
    Some(())
}

impl super::SkillDirs {
    /// A plain global can shadow a requested library. Verify that the
    /// library contains skills without making the losing source required.
    pub(crate) fn shadowed_library(&self, library: &str) -> Option<SkillSide> {
        let root = self.library_dir(library);
        let meta = super::read_library_meta(&root).ok()?;
        let relative = Path::new(&meta.subdir);
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || skill_names(&root, relative, 4096).names.is_empty()
        {
            return None;
        }
        Some(SkillSide::folder(
            root,
            SkillSourceKind::Library {
                library: library.into(),
            },
        ))
    }
}

pub fn select_setup_source(input: SetupSelectionInput<'_>) -> SetupSelection {
    if input.setup_root.is_project_owned() {
        let path = input.setup_root.skills_dir();
        return SetupSelection {
            selected: Some(path.clone()),
            authoring: path,
            warnings: Vec::new(),
        };
    }
    let root = input.setup_root.path();
    let mut candidates = Vec::new();
    for candidate in input
        .setup_dir
        .into_iter()
        .chain(
            input
                .repo_skill_discovery
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        )
        .chain(std::iter::once(".agents/skills"))
    {
        // Config and definition validation already reject these; keep an
        // absolute or `..` value from ever making `authoring` leave the root.
        let normal = !candidate.is_empty()
            && Path::new(candidate)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)));
        if normal && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    let mut selection = SetupSelection {
        authoring: root.join(candidates[0]),
        ..Default::default()
    };
    // The first real directory is selected even when it is empty or holds no
    // `<name>/SKILL.md`: an empty candidate never falls through to a
    // populated later one. Other existing candidates are not collisions; the
    // agent's discovery inventory reports a real name overlap at launch.
    for candidate in &candidates {
        let path = root.join(candidate);
        let side = SkillSide::folder(&path, SkillSourceKind::SelectedSetup);
        match directory_state(root, Path::new(candidate)) {
            // Only a proven link or non-directory permits skipping an
            // existing path. Let the required resolver and queued admission
            // check uncertain paths instead of selecting a fallback.
            DirectoryState::Directory | DirectoryState::Unreadable => {
                if selection.selected.is_none() {
                    selection.authoring = path.clone();
                    selection.selected = Some(path);
                }
            }
            DirectoryState::NotDirectory => selection.warnings.push(SkillWarning::notice(
                SkillWarningKind::NotARealDirectory,
                side,
                SkillResolution::UseRealDirectory,
            )),
            DirectoryState::Missing if input.setup_dir == Some(*candidate) => {
                selection.warnings.push(SkillWarning::notice(
                    SkillWarningKind::SetupDirMissing,
                    side,
                    SkillResolution::SetSetupDir,
                ))
            }
            DirectoryState::Missing => {}
        }
    }
    selection
}

#[derive(Debug)]
pub struct DiscoveredFolder {
    pub path: PathBuf,
    pub root: PathBuf,
    pub skills: Vec<String>,
    pub declared: bool,
    pub real: bool,
    /// Budget or I/O prevented a full name listing.
    pub incomplete: bool,
}

/// Advisory inventory: a changed or unreadable path never refuses a launch.
pub fn repository_inventory(
    directories: &[PathBuf],
    discovery: Option<&[String]>,
    native_home: Option<&Path>,
    selected: Option<&Path>,
) -> Vec<DiscoveredFolder> {
    let paths = repository_discovery_paths(discovery, native_home);
    let mut seen = std::collections::BTreeSet::new();
    let mut folders = Vec::new();
    for root in directories {
        for relative in &paths {
            let path = root.join(relative);
            if selected == Some(path.as_path()) || !seen.insert(path.clone()) {
                continue;
            }
            let state = directory_state(root, relative);
            if state == DirectoryState::Missing {
                continue;
            }
            let inventory = if state == DirectoryState::Directory {
                skill_names(root, relative, 4096)
            } else {
                Inventory::default()
            };
            folders.push(DiscoveredFolder {
                path,
                root: root.clone(),
                skills: inventory.names,
                declared: discovery.is_some(),
                real: state == DirectoryState::Directory,
                incomplete: inventory.incomplete,
            });
        }
    }
    folders
}

/// Whether `home/relative` is an actual skill: a real directory, reached
/// without following links, holding a regular `SKILL.md`. An empty or
/// helper-only child directory with the same name is not a skill.
pub fn host_skill_present(home: &Path, relative: &Path) -> bool {
    #[cfg(unix)]
    {
        use nix::{
            fcntl::AtFlags,
            sys::stat::{fstatat, SFlag},
        };
        open_directory(home, relative).is_ok_and(|dir| {
            fstatat(&dir, "SKILL.md", AtFlags::AT_SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
            })
        })
    }
    #[cfg(not(unix))]
    {
        directory_state(home, relative) == DirectoryState::Directory
            && std::fs::symlink_metadata(home.join(relative).join("SKILL.md"))
                .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(
        root: &SetupRoot,
        configured: Option<&str>,
        declared: Option<&[String]>,
    ) -> SetupSelection {
        select_setup_source(SetupSelectionInput {
            setup_root: root,
            setup_dir: configured,
            repo_skill_discovery: declared,
            repo_label: "app",
        })
    }

    #[test]
    fn bounded_inventory_keeps_verified_names() {
        let sandbox = awman_test_support::TestSandbox::new();
        for name in ["first", "second"] {
            let dir = sandbox.work().join("skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "body").unwrap();
        }
        let partial = skill_names(&sandbox.work(), Path::new("skills"), 1);
        assert!(partial.incomplete);
        assert_eq!(partial.names.len(), 1);
        let complete = skill_names(&sandbox.work(), Path::new("skills"), 2);
        assert!(!complete.incomplete);
        assert_eq!(complete.names, ["first", "second"]);
        assert!(complete.names.contains(&partial.names[0]));
    }

    #[cfg(unix)]
    #[test]
    fn an_uncheckable_primary_candidate_does_not_select_a_fallback() {
        let sandbox = awman_test_support::TestSandbox::new();
        let root = SetupRoot::Repo {
            root: sandbox.work(),
        };
        std::fs::create_dir_all(root.path().join(".agents/skills")).unwrap();
        // ENAMETOOLONG is deterministic even for privileged test runners.
        let uncheckable = "x".repeat(5000);
        let selection = select(&root, Some(&uncheckable), None);
        assert_eq!(selection.selected, Some(root.path().join(&uncheckable)));
        let env = crate::data::config::env::EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            sandbox.awman_home().to_string_lossy().into_owned(),
        )]);
        let dirs = super::super::SkillDirs::from_setup_selection(&env, selection).unwrap();
        assert!(dirs.resolve(false, &[]).is_err());
    }

    #[test]
    fn setup_order_uses_first_existing_and_reports_no_folder_only_alternatives() {
        let sandbox = awman_test_support::TestSandbox::new();
        let root = SetupRoot::Repo {
            root: sandbox.work(),
        };
        let declared = vec![".pi/skills".into(), ".agents/skills".into()];
        let empty = select(&root, None, Some(&declared));
        assert!(empty.selected.is_none());
        assert!(empty.warnings.is_empty());
        assert_eq!(empty.authoring, root.path().join(".pi/skills"));
        for dir in [".agents/skills", ".pi/skills", "custom/skills"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        // Another existing candidate, even a populated one, is not a
        // collision by folder presence alone.
        std::fs::create_dir_all(root.path().join(".agents/skills/review")).unwrap();
        std::fs::write(root.path().join(".agents/skills/review/SKILL.md"), "r").unwrap();
        let selected = select(&root, Some("custom/skills"), Some(&declared));
        assert_eq!(selected.selected, Some(root.path().join("custom/skills")));
        assert!(selected.warnings.is_empty(), "{:?}", selected.warnings);
        // An empty first candidate stays selected; the populated later one
        // is never switched to.
        assert_eq!(
            select(&root, None, Some(&declared)).selected,
            Some(root.path().join(".pi/skills"))
        );
        assert_eq!(
            select(&root, None, None).selected,
            Some(root.path().join(".agents/skills"))
        );
        let missing = select(&root, Some("missing/skills"), Some(&declared));
        assert_eq!(missing.selected, Some(root.path().join(".pi/skills")));
        assert_eq!(missing.warnings.len(), 1);
        assert!(missing
            .warnings
            .iter()
            .all(|w| w.kind == SkillWarningKind::SetupDirMissing
                && !w.is_collision()
                && w.subject.path == root.path().join("missing/skills")));
        // A value that escaped validation never leaves the repository root.
        let escaped: Vec<String> = vec!["/outside".into(), "../sibling".into()];
        let hardened = select(&root, Some("/outside"), Some(&escaped));
        assert_eq!(hardened.selected, Some(root.path().join(".agents/skills")));
        assert!(hardened.authoring.starts_with(root.path()));
        assert!(hardened.warnings.is_empty(), "{:?}", hardened.warnings);
    }

    #[test]
    fn known_non_candidates_are_neither_sources_nor_warnings() {
        let sandbox = awman_test_support::TestSandbox::new();
        let root = SetupRoot::Repo {
            root: sandbox.work(),
        };
        let skill = root.path().join(".claude/skills/review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "body never included in warnings").unwrap();
        let selection = select(&root, None, None);
        assert!(selection.selected.is_none());
        assert!(selection.warnings.is_empty(), "{:?}", selection.warnings);
        assert_eq!(selection.authoring, root.path().join(".agents/skills"));
    }

    #[test]
    fn host_skill_presence_requires_a_regular_skill_file() {
        let sandbox = awman_test_support::TestSandbox::new();
        let home = sandbox.home();
        let native = Path::new(".pi/agent/skills");
        std::fs::create_dir_all(home.join(native).join("empty")).unwrap();
        std::fs::create_dir_all(home.join(native).join("helper")).unwrap();
        std::fs::write(home.join(native).join("helper/notes.md"), "x").unwrap();
        std::fs::create_dir_all(home.join(native).join("real")).unwrap();
        std::fs::write(home.join(native).join("real/SKILL.md"), "x").unwrap();
        assert!(!host_skill_present(&home, &native.join("missing")));
        assert!(!host_skill_present(&home, &native.join("empty")));
        assert!(!host_skill_present(&home, &native.join("helper")));
        assert!(host_skill_present(&home, &native.join("real")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                home.join(native).join("real"),
                home.join(native).join("linked"),
            )
            .unwrap();
            assert!(!host_skill_present(&home, &native.join("linked")));
        }
    }

    #[cfg(unix)]
    #[test]
    fn linked_candidates_are_skipped_and_inventory_never_follows_them() {
        let sandbox = awman_test_support::TestSandbox::new();
        let root = SetupRoot::Repo {
            root: sandbox.work(),
        };
        std::fs::create_dir_all(root.path().join(".agents/skills/review")).unwrap();
        std::fs::write(
            root.path().join(".agents/skills/review/SKILL.md"),
            "secret body",
        )
        .unwrap();
        std::os::unix::fs::symlink(root.path().join(".agents"), root.path().join("linked"))
            .unwrap();
        let selection = select(&root, Some("linked/skills"), None);
        assert_eq!(selection.selected, Some(root.path().join(".agents/skills")));
        assert_eq!(
            selection.warnings[0].kind,
            SkillWarningKind::NotARealDirectory
        );
        let folders = repository_inventory(
            &[root.path().into()],
            Some(&["linked/skills".into(), ".agents/skills".into()]),
            None,
            selection.selected.as_deref(),
        );
        assert_eq!(folders.len(), 1);
        assert!(!folders[0].real);
        assert!(folders[0].skills.is_empty());
    }

    #[test]
    fn project_owned_setup_ignores_repository_configuration() {
        use crate::data::project::{ProjectDirName, ProjectId, ProjectName};
        let id = ProjectId::new();
        let root = SetupRoot::Project {
            root: "/private/project".into(),
            project_id: id,
            dir_name: ProjectDirName::derive(&ProjectName::parse("Example").unwrap(), id, &[]),
        };
        let selection = select(&root, Some("missing"), Some(&[".pi/skills".into()]));
        assert_eq!(selection.selected, Some(root.skills_dir()));
        assert!(selection.warnings.is_empty());
    }
}
