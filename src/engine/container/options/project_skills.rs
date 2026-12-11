//! Narrow exception for hiding native repository skills. Arbitrary overlays
//! still cannot cover any part of a project repository.
use super::{MountGuard, OverlayPermission, OverlaySpec};
use crate::data::mount_authority::SourceIdentity;
use crate::data::project::{MountedRepo, ProjectLaunchView};
use crate::engine::error::EngineError;
use std::path::{Path, PathBuf};

/// The only permitted settings/skills overlap. Constructed from owned staged
/// settings and the resolved immutable skill carrier, never user overlays.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsSkillMount {
    settings: OverlaySpec,
    skills: OverlaySpec,
}

impl SettingsSkillMount {
    pub(crate) fn new(settings: OverlaySpec, skills: OverlaySpec) -> Self {
        Self { settings, skills }
    }

    pub(super) fn allows(&self, a: &OverlaySpec, b: &OverlaySpec) -> bool {
        self.settings.permission == OverlayPermission::ReadWrite
            && self.skills.permission == OverlayPermission::ReadOnly
            && self.skills.container_path != self.settings.container_path
            && self
                .skills
                .container_path
                .starts_with(&self.settings.container_path)
            && ((a == &self.settings && b == &self.skills)
                || (b == &self.settings && a == &self.skills))
    }
}

/// Why a project skill mask is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SkillMaskRefusal {
    #[error("skill_delivery_unsupported: skill mask is outside project repositories; select an admitted repository skill path")]
    OutsideRepositories,
    #[error("skill_delivery_unsupported: skill mask would hide a whole project repository; select a native skill subdirectory")]
    WholeRepository,
    #[error("skill_delivery_unsupported: skill mask would hide the working directory; launch from outside the native skill directory")]
    WorkingDirectory,
    #[error("skill_delivery_unsupported: project skill mask source or destination changed; restore real skill directories and retry the launch")]
    Changed,
}

/// Seals discovery as well as the masks. An absent path becoming a native
/// skill directory must refuse launch, including for an empty selected set
/// or an adapter with unknown discovery. Only the engine can mint this guard.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSkillDiscovery {
    directories: Vec<PathBuf>,
    paths: Vec<PathBuf>,
    sources: Vec<PathBuf>,
    masks_required: bool,
}

impl ProjectSkillDiscovery {
    pub(crate) fn prepare(
        directories: Vec<PathBuf>,
        discovery: Option<&[String]>,
        native_home: Option<&Path>,
    ) -> Result<Self, EngineError> {
        use crate::data::fs::skill_dirs::{repository_discovery_paths, repository_sources};
        let paths = repository_discovery_paths(discovery, native_home);
        let sources = repository_sources(&directories, &paths)?;
        Ok(Self {
            directories,
            paths,
            sources,
            masks_required: discovery.is_some(),
        })
    }

    pub(super) fn verify(
        &self,
        view: &ProjectLaunchView,
        masks: &[ProjectSkillMask],
    ) -> Result<(), EngineError> {
        use crate::data::fs::skill_dirs::{discovery_directories, repository_sources};
        let cwd = view.plan().repos().iter().find_map(|repo| {
            view.cwd()
                .strip_prefix(&repo.guest_path)
                .ok()
                .map(|path| repo.host_path.join(path))
        });
        let directories = discovery_directories(
            view.plan()
                .repos()
                .iter()
                .map(|repo| repo.host_path.as_path()),
            cwd.as_deref(),
        );
        if directories != self.directories
            || repository_sources(&directories, &self.paths)? != self.sources
            || (self.masks_required
                && (masks.len() != self.sources.len()
                    || self.sources.iter().any(|source| {
                        masks.iter().filter(|mask| &mask.source == source).count() != 1
                    })))
        {
            return Err(SkillMaskRefusal::Changed.into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSkillMask {
    overlay: OverlaySpec,
    guard: MountGuard,
    source: PathBuf,
    repository: PathBuf,
    // Pin both the execution-private empty carrier and every destination
    // directory. Replacing a real directory is a source change too.
    carrier_identity: Option<SourceIdentity>,
    destination_identities: Vec<(PathBuf, Option<SourceIdentity>)>,
}

fn directory_identity(path: &Path) -> Result<Option<SourceIdentity>, SkillMaskRefusal> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| SkillMaskRefusal::Changed)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(SkillMaskRefusal::Changed);
    }
    SourceIdentity::of(path).map_err(|_| SkillMaskRefusal::Changed)
}

/// Where a mask of `source`, inside `repo`, is mounted: its path below the
/// repository and its guest path. The one rule `prepare` and `verify` share:
/// never the whole repository, never over the working directory.
fn mask_target(
    view: &ProjectLaunchView,
    repo: &MountedRepo,
    source: &Path,
) -> Result<(PathBuf, PathBuf), SkillMaskRefusal> {
    let relative = source
        .strip_prefix(&repo.host_path)
        .map_err(|_| SkillMaskRefusal::OutsideRepositories)?;
    if relative.as_os_str().is_empty() {
        return Err(SkillMaskRefusal::WholeRepository);
    }
    let guest = repo.guest_path.join(relative);
    if view.cwd().starts_with(&guest) {
        return Err(SkillMaskRefusal::WorkingDirectory);
    }
    Ok((relative.to_path_buf(), guest))
}

impl ProjectSkillMask {
    pub(crate) fn prepare(
        view: &ProjectLaunchView,
        source: &Path,
        temp: &Path,
    ) -> Result<Self, EngineError> {
        let repo = view
            .plan()
            .repos()
            .iter()
            .find(|repo| source.starts_with(&repo.host_path))
            .ok_or(SkillMaskRefusal::OutsideRepositories)?;
        // Refused before anything is created.
        let (relative, guest) = mask_target(view, repo, source)?;
        let mut cursor = repo.host_path.clone();
        let mut destination_identities = Vec::new();
        for part in relative.components() {
            if !matches!(part, std::path::Component::Normal(_)) {
                return Err(SkillMaskRefusal::Changed.into());
            }
            cursor.push(part);
            destination_identities.push((cursor.clone(), directory_identity(&cursor)?));
        }
        let dir = tempfile::Builder::new()
            .prefix("awman-skill-mask-")
            .tempdir_in(temp)
            .map_err(|e| EngineError::io(temp, e))?;
        let guard = MountGuard::new_dir(dir);
        let carrier_identity = directory_identity(guard.host_path())?;
        Ok(Self {
            overlay: OverlaySpec {
                host_path: guard.host_path().into(),
                container_path: guest,
                permission: OverlayPermission::ReadOnly,
            },
            guard,
            source: source.into(),
            repository: repo.host_path.clone(),
            carrier_identity,
            destination_identities,
        })
    }

    pub(super) fn overlay(&self) -> &OverlaySpec {
        &self.overlay
    }
    pub(super) fn guard(&self) -> &MountGuard {
        &self.guard
    }

    pub(super) fn verify(&self, view: &ProjectLaunchView) -> Result<(), EngineError> {
        let bad = || SkillMaskRefusal::Changed;
        let repo = view
            .plan()
            .repos()
            .iter()
            .find(|r| r.host_path == self.repository)
            .ok_or_else(bad)?;
        let (relative, guest) = mask_target(view, repo, &self.source).map_err(|_| bad())?;
        if self.overlay.container_path != guest
            || self.overlay.host_path != self.guard.host_path()
            || self.overlay.permission != OverlayPermission::ReadOnly
            || directory_identity(self.guard.host_path())? != self.carrier_identity
        {
            return Err(bad().into());
        }
        let mut cursor = repo.host_path.clone();
        let mut destinations = self.destination_identities.iter();
        for part in relative.components() {
            if !matches!(part, std::path::Component::Normal(_)) {
                return Err(bad().into());
            }
            cursor.push(part);
            let Some((path, identity)) = destinations.next() else {
                return Err(bad().into());
            };
            if path != &cursor || directory_identity(&cursor)? != *identity {
                return Err(bad().into());
            }
        }
        if destinations.next().is_some() {
            return Err(bad().into());
        }
        if std::fs::read_dir(self.guard.host_path())
            .map_err(|_| bad())?
            .next()
            .is_some()
        {
            return Err(bad().into());
        }
        Ok(())
    }
}
