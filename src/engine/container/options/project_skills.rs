//! Narrow exception for hiding native repository skills. Arbitrary overlays
//! still cannot cover any part of a project repository.
use super::{MountGuard, OverlayPermission, OverlaySpec};
use crate::{data::project::ProjectLaunchView, engine::error::EngineError};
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

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSkillMask {
    overlay: OverlaySpec,
    guard: MountGuard,
    source: PathBuf,
    repository: PathBuf,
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
            .ok_or_else(|| {
                EngineError::Config("skill mask is outside project repositories".into())
            })?;
        let relative = source
            .strip_prefix(&repo.host_path)
            .expect("matched repository");
        // `verify` refuses a mask over a whole repository; so does this,
        // before anything is created.
        if relative.as_os_str().is_empty() {
            return Err(EngineError::Config(
                "skill mask would hide a whole project repository".into(),
            ));
        }
        let guest = repo.guest_path.join(relative);
        if view.cwd().starts_with(&guest) {
            return Err(EngineError::Config(
                "skill mask would hide the working directory".into(),
            ));
        }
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
        let bad = || EngineError::Config("project skill mask source or destination changed".into());
        let repo = view
            .plan()
            .repos()
            .iter()
            .find(|r| r.host_path == self.repository)
            .ok_or_else(bad)?;
        let relative = self
            .source
            .strip_prefix(&repo.host_path)
            .map_err(|_| bad())?;
        if relative.as_os_str().is_empty()
            || self.overlay.container_path != repo.guest_path.join(relative)
            || view.cwd().starts_with(&self.overlay.container_path)
        {
            return Err(bad());
        }
        let mut cursor = repo.host_path.clone();
        for part in relative.components() {
            if !matches!(part, std::path::Component::Normal(_)) {
                return Err(bad());
            }
            cursor.push(part);
            let meta = std::fs::symlink_metadata(&cursor).map_err(|_| bad())?;
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(bad());
            }
        }
        if std::fs::read_dir(self.guard.host_path())
            .map_err(|_| bad())?
            .next()
            .is_some()
        {
            return Err(bad());
        }
        Ok(())
    }
}
