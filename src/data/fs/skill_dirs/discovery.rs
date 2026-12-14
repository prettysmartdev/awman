//! No-follow setup selection and best-effort discovery inventory.
use super::{repository_discovery_paths, REPOSITORY_SKILL_DISCOVERY_PATHS};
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
        Err(_) => DirectoryState::Unreadable,
    }
}

/// Names only, never skill file contents. An exhausted budget is an unknown
/// listing, rather than evidence that the directory is empty.
#[cfg(unix)]
fn skill_names(root: &Path, relative: &Path) -> Option<Vec<String>> {
    use crate::data::fs::safe_tree::platform;
    use nix::{
        fcntl::AtFlags,
        sys::stat::{fstatat, SFlag},
    };
    use std::os::unix::ffi::OsStrExt;
    let dir = open_directory(root, relative).ok()?;
    let listing = nix::dir::Dir::from_fd(nix::unistd::dup(&dir).ok()?).ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    let mut skills = Vec::new();
    for (count, entry) in listing.into_iter().enumerate() {
        if count > 4096 || std::time::Instant::now() > deadline {
            return None;
        }
        let entry = entry.ok()?;
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let Some(text) = name.to_str() else {
            continue;
        };
        let Ok(child) = platform::open_dir_at(&dir, name) else {
            continue;
        };
        if fstatat(&child, "SKILL.md", AtFlags::AT_SYMLINK_NOFOLLOW).is_ok_and(|stat| {
            SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
        }) {
            skills.push(text.into());
        }
    }
    skills.sort();
    Some(skills)
}

#[cfg(not(unix))]
fn skill_names(root: &Path, relative: &Path) -> Option<Vec<String>> {
    let mut skills = Vec::new();
    for (count, entry) in std::fs::read_dir(root.join(relative)).ok()?.enumerate() {
        if count >= 4096 {
            return None;
        }
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let file = std::fs::symlink_metadata(entry.path().join("SKILL.md")).ok();
        if file.is_some_and(|m| m.is_file() && !m.file_type().is_symlink()) {
            skills.push(entry.file_name().to_str()?.into());
        }
    }
    skills.sort();
    Some(skills)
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
    for candidate in &candidates {
        let path = root.join(candidate);
        let side = SkillSide::folder(&path, SkillSourceKind::SelectedSetup);
        match directory_state(root, Path::new(candidate)) {
            DirectoryState::Directory => {
                if let Some(selected) = &selection.selected {
                    selection.warnings.push(SkillWarning {
                        kind: SkillWarningKind::SetupCandidateNotSelected,
                        subject: SkillSide::folder(selected, SkillSourceKind::SelectedSetup),
                        other: Some(SkillSide::folder(
                            &path,
                            SkillSourceKind::RepositoryDiscovery {
                                repository: input.repo_label.into(),
                                declared: input.repo_skill_discovery.is_some_and(|paths| {
                                    paths.iter().any(|entry| entry.as_str() == *candidate)
                                }),
                            },
                        )),
                        outcome: SkillOutcome::SubjectWins,
                        resolution: SkillResolution::SetSetupDir,
                    });
                } else {
                    selection.authoring = path.clone();
                    selection.selected = Some(path);
                }
            }
            DirectoryState::Unreadable => selection.warnings.push(SkillWarning::notice(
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
    if selection.selected.is_none() {
        for candidate in REPOSITORY_SKILL_DISCOVERY_PATHS {
            if candidates.contains(candidate) {
                continue;
            }
            if directory_state(root, Path::new(candidate)) == DirectoryState::Directory
                && skill_names(root, Path::new(candidate)).is_none_or(|names| !names.is_empty())
            {
                selection.warnings.push(SkillWarning::notice(
                    SkillWarningKind::UnselectedSkillFolder,
                    SkillSide::folder(
                        root.join(candidate),
                        SkillSourceKind::RepositoryDiscovery {
                            repository: input.repo_label.into(),
                            declared: false,
                        },
                    ),
                    SkillResolution::SetSetupDir,
                ));
            }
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
            let names = if state == DirectoryState::Directory {
                skill_names(root, relative)
            } else {
                None
            };
            let incomplete = names.is_none();
            folders.push(DiscoveredFolder {
                path,
                root: root.clone(),
                skills: names.unwrap_or_default(),
                declared: discovery.is_some(),
                real: state == DirectoryState::Directory,
                incomplete,
            });
        }
    }
    folders
}

/// Existence check for host native skills, with the same no-follow walk.
pub fn host_skill_exists(home: &Path, relative: &Path) -> bool {
    directory_state(home, relative) == DirectoryState::Directory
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
    fn setup_order_uses_first_existing_and_reports_every_alternative() {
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
        let selected = select(&root, Some("custom/skills"), Some(&declared));
        assert_eq!(selected.selected, Some(root.path().join("custom/skills")));
        assert_eq!(selected.warnings.len(), 2);
        assert!(selected
            .warnings
            .iter()
            .all(|w| w.kind == SkillWarningKind::SetupCandidateNotSelected
                && w.resolution == SkillResolution::SetSetupDir
                && w.outcome == SkillOutcome::SubjectWins));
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
        assert!(missing
            .warnings
            .iter()
            .any(|w| w.kind == SkillWarningKind::SetupDirMissing
                && w.subject.path == root.path().join("missing/skills")));
        // A value that escaped validation never leaves the repository root.
        let escaped: Vec<String> = vec!["/outside".into(), "../sibling".into()];
        let hardened = select(&root, Some("/outside"), Some(&escaped));
        assert_eq!(hardened.selected, Some(root.path().join(".agents/skills")));
        assert!(hardened.authoring.starts_with(root.path()));
        assert!(hardened.warnings.is_empty(), "{:?}", hardened.warnings);
    }

    #[test]
    fn known_non_candidates_are_reported_without_becoming_sources() {
        let sandbox = awman_test_support::TestSandbox::new();
        let root = SetupRoot::Repo {
            root: sandbox.work(),
        };
        let skill = root.path().join(".claude/skills/review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "body never included in warnings").unwrap();
        let selection = select(&root, None, None);
        assert!(selection.selected.is_none());
        assert_eq!(selection.warnings.len(), 1);
        assert_eq!(
            selection.warnings[0].kind,
            SkillWarningKind::UnselectedSkillFolder
        );
        assert_eq!(
            selection.warnings[0].subject.path,
            root.path().join(".claude/skills")
        );
        assert_eq!(
            selection.warnings[0].resolution,
            SkillResolution::SetSetupDir
        );
        assert!(selection.warnings[0].text().contains("set skills.setupDir"));
        assert!(!selection.warnings[0].text().contains("body never"));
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
