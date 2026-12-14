//! Exact overlap permission for private settings and native skill delivery.
use super::{OverlayPermission, OverlaySpec};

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
