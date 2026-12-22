//! Task-owned image recipe scaffolding (Layer 1).

use crate::data::session::AgentName;
use crate::engine::error::EngineError;
use std::path::Path;

pub const SESSION_LABEL_KEY: &str = "awman.session";
pub const TASK_LABEL_KEY: &str = "awman.squad.task";

/// Scaffold a squad directory task's task-owned image context (WI 0105):
/// `Dockerfile.dev` and `.awman/Dockerfile.<agent>` for `agents`,
/// create-if-missing, never overwriting an edited file.
///
/// Agent definitions resolve from `definition_root` — the task's session
/// root, which for a custom non-Git task is its chosen directory — so the
/// same custom definitions (and approvals) apply wherever the recipes
/// live. Only the context is written.
pub async fn ensure_task_image_context(
    env: &crate::data::config::env::EnvSnapshot,
    context: &crate::data::fs::squad_paths::TaskImageContext,
    definition_root: &Path,
    agents: &[String],
) -> Result<Vec<String>, EngineError> {
    let mut definitions = Vec::new();
    for agent in agents {
        let name = AgentName::new(agent)?;
        definitions.push(crate::engine::agent::AgentRegistry::resolve(
            env,
            &name,
            Some(definition_root),
        )?);
    }
    ensure_task_image_context_for(context, definitions).await
}

/// Provision recipes from the definitions already admitted for this run.
pub(crate) async fn ensure_task_image_context_for(
    context: &crate::data::fs::squad_paths::TaskImageContext,
    definitions: Vec<crate::engine::agent::ResolvedAgent>,
) -> Result<Vec<String>, EngineError> {
    context.ensure_project_recipe(crate::data::templates::project_dockerfile_dev())?;
    provision_agent_recipes(context.root(), definitions).await
}

async fn provision_agent_recipes(
    root: &Path,
    definitions: Vec<crate::engine::agent::ResolvedAgent>,
) -> Result<Vec<String>, EngineError> {
    // A task context's recipes are read as a repository's are.
    let recipes = crate::engine::agent::image_freshness::RecipeReader::repository(root);
    let base_tag = crate::data::image_tags::project_image_tag(root);
    let mut warnings = Vec::new();
    for def in definitions {
        let sync =
            crate::engine::agent::provision_agent_dockerfile(&def, &recipes, &base_tag).await?;
        warnings.extend(sync.warnings);
    }
    Ok(warnings)
}
