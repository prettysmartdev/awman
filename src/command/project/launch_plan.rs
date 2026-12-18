//! Command-owned admission of an immutable, fully authorized project layout.
use crate::data::project::ProjectErrorCode;
use crate::{
    command::error::CommandError,
    data::{
        config::LaunchMode,
        project::{
            ProjectLaunchView, ProjectWorkspaceInput, RepoCheckout, ResolvedProjectWorkspace,
        },
        session::{AgentName, Session},
        workspace::WorkspaceAccess,
    },
    engine::{
        agent::{AgentEngine, ResolvedAgent},
        agent_runtime::AgentRuntimeEngine,
        git::GitEngine,
    },
};
use std::{path::PathBuf, sync::Arc};
pub struct LaunchPlanRequest<'a> {
    pub access: WorkspaceAccess,
    pub agent: Option<&'a AgentName>,
    pub other_guest_paths: Vec<PathBuf>,
    pub checkouts: &'a [RepoCheckout],
}
fn invalid(e: impl std::fmt::Display) -> CommandError {
    CommandError::ProjectUnavailable {
        name: "workspace".into(),
        code: ProjectErrorCode::ProjectWorkspaceInvalid,
        reason: e.to_string(),
    }
}
fn capable(runtime: &dyn AgentRuntimeEngine) -> Result<(), CommandError> {
    if !runtime.capabilities().project_workspace() {
        return Err(CommandError::ProjectRuntimeUnsupported {
            runtime: runtime.display_name().into(),
        });
    }
    Ok(())
}
pub fn resolve_launch_plan(
    session: &Session,
    runtime: &dyn AgentRuntimeEngine,
    git: &GitEngine,
    request: LaunchPlanRequest<'_>,
) -> Result<Option<Arc<ResolvedProjectWorkspace>>, CommandError> {
    if session.project_membership().is_none() {
        return Ok(None);
    }
    capable(runtime)?;
    let pin = session.project().ok_or(CommandError::ProjectPlanMissing)?;
    if session.project_membership() != Some(&pin.membership()) {
        return Err(invalid("session membership differs from pin"));
    }
    for binding in &pin.bindings {
        binding
            .authority
            .check_workspace(&binding.host_root)
            .map_err(|e| CommandError::ProjectBindingUnavailable {
                slug: binding.slug.to_string(),
                reason: e.to_string(),
            })?;
        let meta = std::fs::symlink_metadata(&binding.host_root).map_err(invalid)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(invalid("repository root is not a real directory"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o444 == 0 || meta.permissions().mode() & 0o111 == 0 {
                return Err(CommandError::ProjectBindingUnavailable {
                    slug: binding.slug.to_string(),
                    reason: "required repository has no read/traversal permission".into(),
                });
            }
        }
        // A successful metadata lookup alone does not prove traversal/read access.
        std::fs::read_dir(&binding.host_root).map_err(|e| {
            CommandError::ProjectBindingUnavailable {
                slug: binding.slug.to_string(),
                reason: e.to_string(),
            }
        })?;
    }
    let dockerfile = session
        .effective_config()
        .dockerfile_path(pin.setup_root.path());
    let mut plan = ResolvedProjectWorkspace::build(ProjectWorkspaceInput {
        pin,
        access: request.access,
        project_dockerfile_override: Some(&dockerfile),
        agent: request.agent.map(|a| a.as_str()),
        other_guest_paths: &request.other_guest_paths,
    })
    .map_err(invalid)?;
    for checkout in request.checkouts {
        let binding = pin
            .binding(checkout.binding)
            .ok_or_else(|| invalid("unknown worktree binding"))?;
        if git.validate_worktree_owner(&binding.host_root, &checkout.run_checkout)?
            != checkout.git_common_dir
        {
            return Err(invalid(
                "worktree common directory differs from verified owner",
            ));
        }
    }
    let mut checkouts = request.checkouts.to_vec();
    // A binding can itself already be a registered linked worktree. Its external
    // Git metadata is still an explicit mount, never a parent workspace grant.
    for binding in &pin.bindings {
        if binding.is_git
            && binding.host_root.join(".git").is_file()
            && !checkouts.iter().any(|c| c.binding == binding.id)
        {
            let common = git.validate_worktree_owner(&binding.host_root, &binding.host_root)?;
            checkouts.push(RepoCheckout {
                binding: binding.id,
                original_root: binding.host_root.clone(),
                run_checkout: binding.host_root.clone(),
                branch: String::new(),
                base: None,
                git_common_dir: common,
                created_by_run: false,
            });
        }
    }
    if !checkouts.is_empty() {
        plan = plan.rerooted(&checkouts).map_err(invalid)?;
    }
    plan.validate_layout(&request.other_guest_paths)
        .map_err(invalid)?;
    crate::engine::container::options::validate_project_sources(&plan, session.env())?;
    reverify_launch_plan(&plan, runtime, git)?;
    Ok(Some(Arc::new(plan)))
}
/// Verifies saved source identities and worktree backlinks, never grants new authorization.
/// Recovery admission must also reauthorize the pin with the current principal (SESS).
pub fn reverify_launch_plan(
    plan: &ResolvedProjectWorkspace,
    runtime: &dyn AgentRuntimeEngine,
    git: &GitEngine,
) -> Result<(), CommandError> {
    capable(runtime)?;
    plan.verify_sources().map_err(invalid)?;
    crate::engine::container::options::protected_git::require_view_support(
        &plan.git_plans(),
        runtime.protected_git_view(),
        runtime.display_name(),
    )?;
    for repo in plan.repos() {
        if repo.host_path != repo.original_root || !repo.git_dirs.is_empty() {
            let common = git.validate_worktree_owner(&repo.original_root, &repo.host_path)?;
            if !repo.git_dirs.contains(&common) {
                return Err(invalid("worktree owner is no longer authorized"));
            }
        }
    }
    Ok(())
}
pub fn preflight_project_agent(
    plan: &ResolvedProjectWorkspace,
    engine: &AgentEngine,
    session: &Session,
    agent: &AgentName,
    launch_mode: LaunchMode,
) -> Result<(), CommandError> {
    capable(engine.runtime().as_ref())?;
    let def = engine.resolve_definition(session, agent)?;
    preflight_project_definition(plan, engine, session, agent, &def, launch_mode)
}

/// [`preflight_project_agent`] for a caller that already admitted the
/// agent's `definition`: the definition is never resolved again by name.
pub fn preflight_project_definition(
    plan: &ResolvedProjectWorkspace,
    engine: &AgentEngine,
    session: &Session,
    agent: &AgentName,
    def: &ResolvedAgent,
    launch_mode: LaunchMode,
) -> Result<(), CommandError> {
    capable(engine.runtime().as_ref())?;
    if session.project() != Some(plan.pin())
        || session.effective_config().project_revision() != Some(plan.config_revision())
        || session.effective_config().setup_source() != Some(plan.setup_source())
        || session.project_membership() != Some(&plan.pin().membership())
    {
        return Err(invalid("project plan differs from session pin"));
    }
    let view = ProjectLaunchView::new(
        Arc::new(plan.clone()),
        agent.as_str(),
        plan.primary_cwd(),
        plan.access(),
    )
    .map_err(invalid)?;
    AgentEngine::preflight_project_definition(&view, def, launch_mode)?;
    super::skills::preflight(session, def)?;
    Ok(())
}

/// [`resolve_launch_plan`], then [`preflight_project_agent`] for the
/// request's agent: the plan a launch on `engine` admits, or `None` outside a
/// named project.
pub fn admit_launch_plan(
    session: &Session,
    engine: &AgentEngine,
    git: &GitEngine,
    request: LaunchPlanRequest<'_>,
    launch_mode: LaunchMode,
) -> Result<Option<Arc<ResolvedProjectWorkspace>>, CommandError> {
    admit_launch_plan_for(session, engine, git, request, None, launch_mode)
}

/// [`admit_launch_plan`] with the request agent's admitted `definition`
/// (WI 0142), so the plan is checked against exactly what was admitted.
/// `None` resolves the request's agent by name.
pub fn admit_launch_plan_for(
    session: &Session,
    engine: &AgentEngine,
    git: &GitEngine,
    request: LaunchPlanRequest<'_>,
    definition: Option<&ResolvedAgent>,
    launch_mode: LaunchMode,
) -> Result<Option<Arc<ResolvedProjectWorkspace>>, CommandError> {
    let agent = request.agent;
    let plan = resolve_launch_plan(session, engine.runtime().as_ref(), git, request)?;
    match (&plan, agent, definition) {
        (Some(plan), Some(agent), Some(def)) => {
            preflight_project_definition(plan, engine, session, agent, def, launch_mode)?
        }
        (Some(plan), Some(agent), None) => {
            preflight_project_agent(plan, engine, session, agent, launch_mode)?
        }
        _ => {}
    }
    Ok(plan)
}
