//! Setup-aware skill discovery. Sibling repositories are never selected;
//! their native discovery remains visible and is reported at launch.
use crate::{
    command::error::CommandError,
    data::{
        fs::skill_dirs::{
            select_setup_source, ResolvedSkills, SetupSelection, SetupSelectionInput, SkillDirs,
        },
        project::SetupRoot,
        session::{AgentName, Session},
    },
    engine::agent::definition::AgentDefinition,
};

pub fn selection(session: &Session, root: &SetupRoot, def: &AgentDefinition) -> SetupSelection {
    select_setup_source(SetupSelectionInput {
        setup_root: root,
        setup_dir: session.effective_config().skills_setup_dir(),
        repo_skill_discovery: def.repo_skill_discovery.as_deref(),
        repo_label: session
            .project()
            .map_or("primary", |pin| pin.primary_binding().slug.as_str()),
    })
}

/// The same agent-specific set used by native and ACP delivery. This lookup
/// returns notices; the shared launch boundary reports them once.
pub fn discover(
    session: &Session,
    def: &AgentDefinition,
    include_all: bool,
    names: &[String],
) -> Result<ResolvedSkills, CommandError> {
    let dirs = if session.project_membership().is_some() {
        let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
        SkillDirs::from_setup_selection(session.env(), selection(session, &pin.setup_root, def))?
    } else {
        SkillDirs::from_env(session.env(), None)?
    };
    Ok(dirs.resolve(include_all, names)?)
}

/// Validate selected bytes before allocation. Automatic skills for an agent
/// without native delivery are reported by the engine, without refusing.
pub fn preflight(session: &Session, def: &AgentDefinition) -> Result<(), CommandError> {
    discover(session, def, false, &[])?;
    Ok(())
}

/// Refuse an undeliverable request before image preparation. Reads the same
/// sources as launch discovery; stages nothing and creates no mounts.
pub fn preflight_delivery(
    session: &Session,
    agent: &AgentName,
    def: &AgentDefinition,
    include_all: bool,
    names: &[String],
) -> Result<(), CommandError> {
    use crate::data::skill_warning::SkillSourceKind;
    use crate::engine::overlay::{OverlayEngine, SkillDeliveryCheck};
    let project = session.project_membership().is_some();
    let mut check = SkillDeliveryCheck {
        names,
        project,
        delivers_files: false,
        bulk_requested: false,
    };
    OverlayEngine::check_skill_delivery(def, agent, &check)?;
    if project {
        let resolved = discover(session, def, include_all, names)?;
        check.delivers_files = !resolved.files.is_empty();
        check.bulk_requested = include_all
            && resolved
                .origins
                .values()
                .any(|side| side.source != SkillSourceKind::SelectedSetup);
        OverlayEngine::check_skill_delivery(def, agent, &check)?;
    } else {
        OverlayEngine::preflight_default_skill_delivery(session.env(), def, agent, include_all)?;
    }
    Ok(())
}
