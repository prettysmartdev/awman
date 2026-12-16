//! Advisory repository discovery over the actual mounted checkouts.
//!
//! A repository folder is reported as a collision only when it holds a skill
//! (`<name>/SKILL.md`) whose directory name is also a delivered skill name.
//! Folder presence alone, an empty or missing selected source, and an
//! unselected setup candidate are never collisions. Inventory is advisory:
//! an unreadable or bounded listing is a separate diagnostic and never
//! manufactures a collision or refuses a launch.
use super::definition::AgentDefinition;
use crate::data::{
    fs::skill_dirs::{discovery_directories, repository_inventory},
    project::ProjectLaunchView,
    session::Session,
    skill_warning::*,
};
use std::path::{Path, PathBuf};

pub(super) fn repository_warnings(
    session: &Session,
    def: &AgentDefinition,
    view: Option<&ProjectLaunchView>,
    delivered: &[SkillSide],
    selected: Option<&Path>,
    explicit: bool,
) -> Vec<SkillWarning> {
    if view.is_none() && !explicit {
        return Vec::new();
    }
    let (roots, cwd): (Vec<PathBuf>, Option<PathBuf>) = match view {
        Some(view) => (
            view.plan()
                .repos()
                .iter()
                .map(|repo| repo.host_path.clone())
                .collect(),
            view.plan().repos().iter().find_map(|repo| {
                view.cwd()
                    .strip_prefix(&repo.guest_path)
                    .ok()
                    .map(|relative| repo.host_path.join(relative))
            }),
        ),
        None => (
            vec![session.git_root().into()],
            Some(session.working_dir().into()),
        ),
    };
    let directories = discovery_directories(roots.iter().map(PathBuf::as_path), cwd.as_deref());
    // The selected folder is read from the admitted original checkout. A
    // session worktree of that repository holds the same folder at another
    // path; seen there it is still the selected source, not a collision.
    let selected_copies: Vec<PathBuf> = match (view, selected) {
        (Some(view), Some(selected)) => std::iter::once(selected.to_path_buf())
            .chain(view.plan().repos().iter().filter_map(|repo| {
                selected
                    .strip_prefix(&repo.original_root)
                    .ok()
                    .map(|relative| repo.host_path.join(relative))
            }))
            .collect(),
        _ => Vec::new(),
    };
    // `skills.setupDir` selects nothing for project-owned setup.
    let setup_dir_applies =
        view.is_some_and(|view| !view.plan().pin().setup_root.is_project_owned());
    let mut warnings = Vec::new();
    for folder in repository_inventory(
        &directories,
        def.repo_skill_discovery.as_deref(),
        def.skills_mount.as_deref().map(Path::new),
        selected,
    ) {
        let repo = view.and_then(|v| {
            v.plan()
                .repos()
                .iter()
                .find(|r| folder.path.starts_with(&r.host_path))
        });
        let label = repo.map(|r| r.slug.as_str().to_owned()).unwrap_or_else(|| {
            session
                .git_root()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let side = SkillSide::folder(
            &folder.path,
            SkillSourceKind::RepositoryDiscovery {
                repository: label,
                declared: folder.declared,
            },
        );
        if !folder.real {
            warnings.push(SkillWarning::notice(
                SkillWarningKind::NotARealDirectory,
                side,
                SkillResolution::ReplaceLink,
            ));
            continue;
        }
        if folder.incomplete {
            // Unknown names: neither a collision nor its absence is claimed.
            warnings.push(SkillWarning::notice(
                SkillWarningKind::InventoryIncomplete,
                side.clone(),
                SkillResolution::InventoryAdvisory,
            ));
        }
        let selected_copy = selected_copies.contains(&folder.path);
        for source in delivered {
            // A worktree may contain additional names absent from the
            // admitted checkout. Those can still overlap global delivery.
            if selected_copy && source.source == SkillSourceKind::SelectedSetup {
                continue;
            }
            let names: Vec<String> = source
                .skills
                .iter()
                .filter(|name| {
                    folder.skills.binary_search(name).is_ok()
                        && !source.is_source_at(&folder.path.join(name))
                })
                .cloned()
                .collect();
            if names.is_empty() {
                continue;
            }
            let resolution = match &source.source {
                SkillSourceKind::Overlay { reference } => SkillResolution::ChangeSkillOverlay {
                    reference: reference.clone(),
                },
                _ if !folder.declared => SkillResolution::DeclareRepoSkillDiscovery {
                    agent: def.name.to_string(),
                    setup_dir: setup_dir_applies,
                },
                _ if setup_dir_applies && repo.is_some_and(|r| r.is_primary) => {
                    SkillResolution::SetSetupDir
                }
                _ => SkillResolution::RenameOrRemoveSkill,
            };
            let mut other = side.clone();
            other.skills = names;
            warnings.push(SkillWarning::collision(
                SkillWarningKind::RepositoryDiscovery,
                source.clone(),
                other,
                SkillOutcome::AgentDecides,
                resolution,
            ));
        }
    }
    warnings
}
