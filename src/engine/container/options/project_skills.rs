//! Narrow exception for hiding native repository skills. Arbitrary overlays
//! still cannot cover any part of a project repository.
use super::{MountGuard, OverlayPermission, OverlaySpec};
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
    #[error("skill mask is outside project repositories")]
    OutsideRepositories,
    #[error("skill mask would hide a whole project repository")]
    WholeRepository,
    #[error("skill mask would hide the working directory")]
    WorkingDirectory,
    #[error("project skill mask source or destination changed")]
    Changed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSkillMask {
    overlay: OverlaySpec,
    guard: MountGuard,
    source: PathBuf,
    repository: PathBuf,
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
        let (_, guest) = mask_target(view, repo, source)?;
        let dir = tempfile::Builder::new()
            .prefix("awman-skill-mask-")
            .tempdir_in(temp)
            .map_err(|e| EngineError::io(temp, e))?;
        let guard = MountGuard::new_dir(dir);
        Ok(Self {
            overlay: OverlaySpec {
                host_path: guard.host_path().into(),
                container_path: guest,
                permission: OverlayPermission::ReadOnly,
            },
            guard,
            source: source.into(),
            repository: repo.host_path.clone(),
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
        if self.overlay.container_path != guest {
            return Err(bad().into());
        }
        let mut cursor = repo.host_path.clone();
        for part in relative.components() {
            if !matches!(part, std::path::Component::Normal(_)) {
                return Err(bad().into());
            }
            cursor.push(part);
            let meta = std::fs::symlink_metadata(&cursor).map_err(|_| bad())?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(bad().into());
            }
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
