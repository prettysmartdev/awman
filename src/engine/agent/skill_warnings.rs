//! Advisory repository discovery over the actual mounted checkouts.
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
        (Some(view), Some(selected)) => view
            .plan()
            .repos()
            .iter()
            .filter_map(|repo| {
                selected
                    .strip_prefix(&repo.original_root)
                    .ok()
                    .map(|relative| repo.host_path.join(relative))
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut warnings = Vec::new();
    for folder in repository_inventory(
        &directories,
        def.repo_skill_discovery.as_deref(),
        def.skills_mount.as_deref().map(Path::new),
        selected,
    )
    .into_iter()
    .filter(|folder| !selected_copies.contains(&folder.path))
    {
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
        let mut side = SkillSide::folder(
            &folder.path,
            SkillSourceKind::RepositoryDiscovery {
                repository: label,
                declared: folder.declared,
            },
        );
        if !folder.real || folder.incomplete {
            warnings.push(SkillWarning::notice(
                SkillWarningKind::NotARealDirectory,
                side.clone(),
                SkillResolution::UseRealDirectory,
            ));
            if !folder.real {
                continue;
            }
        }
        let resolution = if !folder.declared {
            SkillResolution::DeclareRepoSkillDiscovery {
                agent: def.name.to_string(),
            }
        } else if repo.is_some_and(|r| r.is_primary) {
            SkillResolution::SetSetupDir
        } else {
            SkillResolution::RenameOrRemoveSkill
        };
        let mut overlap = false;
        for source in delivered {
            let names: Vec<String> = source
                .skills
                .iter()
                .filter(|name| folder.skills.contains(name))
                .cloned()
                .collect();
            if names.is_empty() {
                continue;
            }
            overlap = true;
            side.skills = names;
            warnings.push(SkillWarning {
                kind: SkillWarningKind::RepositoryDiscovery,
                subject: source.clone(),
                other: Some(side.clone()),
                outcome: SkillOutcome::AgentDecides,
                resolution: resolution.clone(),
            });
        }
        if view.is_some() && !overlap && (!folder.skills.is_empty() || folder.incomplete) {
            let anchor = selected
                .map(|path| SkillSide::folder(path, SkillSourceKind::SelectedSetup))
                .or_else(|| {
                    delivered
                        .first()
                        .map(|source| SkillSide::folder(&source.path, source.source.clone()))
                })
                .unwrap_or_else(|| {
                    SkillSide::folder(
                        selected
                            .or_else(|| view.map(|view| view.plan().pin().setup_root.path()))
                            .unwrap_or_else(|| session.git_root()),
                        SkillSourceKind::SelectedSetup,
                    )
                });
            side.skills.clear();
            warnings.push(SkillWarning {
                kind: SkillWarningKind::RepositoryDiscovery,
                subject: anchor,
                other: Some(side),
                outcome: SkillOutcome::AgentDecides,
                resolution,
            });
        }
    }
    warnings
}
