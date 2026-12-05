//! Setup-aware skill source selection (WI 0118, F08).
//!
//! One admitted `SetupRoot` selects one skill source: a primary-repo setup
//! reads that repository's supported skill path; project-owned setup reads
//! `<project>/.awman/skills`. Global library skills are resolved separately
//! with documented precedence. A sibling bound repository never supplies or
//! shadows skills, and a missing directory never falls back to one. The one
//! resolved set feeds every delivery mode (native directory, overlay, ACP,
//! sandbox); an unsupported required delivery is refused or reported.

use crate::{
    command::error::CommandError,
    data::{
        fs::skill_dirs::{ResolvedSkills, SkillDirs},
        session::Session,
    },
    engine::{agent::definition::AgentDefinition, error::EngineError},
};

/// Discovery and native/ACP overlay delivery share this setup selector and
/// precedence contract. Default sessions retain explicit global delivery.
pub fn discover(
    session: &Session,
    include_all: bool,
    names: &[String],
) -> Result<ResolvedSkills, CommandError> {
    let dirs = if session.project_membership().is_some() {
        let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
        SkillDirs::from_setup_root(session.env(), &pin.setup_root)?
    } else {
        SkillDirs::from_env(session.env(), None)?
    };
    Ok(dirs.resolve(include_all, names)?)
}

/// Refuse a required delivery before launch allocation. Sandbox project
/// capability is checked by resolve_launch_plan, before reaching this helper.
pub fn preflight(session: &Session, def: &AgentDefinition) -> Result<(), CommandError> {
    if let (Some(pin), Some(native)) = (session.project(), &def.skills_mount) {
        let dirs = SkillDirs::from_setup_root(session.env(), &pin.setup_root)?;
        // The launch cwd is the primary root or its subdirectory.
        let cwd = pin
            .bindings
            .iter()
            .find(|binding| binding.id == pin.primary)
            .map(|binding| match &pin.subdir {
                Some(subdir) => binding.host_root.join(subdir),
                None => binding.host_root.clone(),
            });
        let directories = crate::data::fs::skill_dirs::discovery_directories(
            pin.bindings
                .iter()
                .map(|binding| binding.host_root.as_path()),
            cwd.as_deref(),
        );
        match def.repo_skill_discovery.as_deref() {
            Some(discovery) => {
                dirs.repository_masks(&directories, discovery, std::path::Path::new(native))?;
            }
            None => {
                dirs.check_repository_discovery(&directories, None, std::path::Path::new(native))?
            }
        }
    }
    if !discover(session, false, &[])?.files.is_empty() && def.skills_mount.is_none() {
        return Err(EngineError::Config(format!(
            "skill_delivery_unsupported: {} has no native skill directory",
            def.name
        ))
        .into());
    }
    Ok(())
}
