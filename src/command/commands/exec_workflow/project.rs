//! Named-project workflow admission (WI 0045 §12).
//!
//! Everything here runs before prerequisites, worktrees, setup or any agent:
//! `repo` selectors and `context(project)` scopes are checked against the
//! session, and the invocation's one immutable workspace plan is resolved and
//! preflighted for every agent the workflow can launch. A Default session
//! passes straight through with its existing behaviour.

use super::*;

/// The bound slugs and the primary slug of a pinned named session. `None`
/// for Default (no bindings to select).
pub(crate) fn project_slugs(session: &Session) -> Option<(Vec<String>, String)> {
    let pin = session.project()?;
    Some((
        pin.bindings.iter().map(|b| b.slug.to_string()).collect(),
        pin.primary_binding().slug.to_string(),
    ))
}

/// Check `repo` selectors and context scopes of every workflow, step,
/// setup and teardown overlay list before step one.
pub(crate) fn preflight_project_workflow(
    workflow: &Workflow,
    session: &Session,
    cli_typed: &[TypedOverlay],
    caller_source: crate::data::config::overlays::OverlaySource,
) -> Result<(), CommandError> {
    if session.project_membership().is_some() && session.project().is_none() {
        return Err(CommandError::ProjectPlanMissing);
    }
    let slugs = project_slugs(session);
    workflow
        .validate_repo_selectors(
            slugs.as_ref().map(|(s, _)| s.as_slice()),
            slugs.as_ref().map(|(_, p)| p.as_str()),
        )
        .map_err(|e| CommandError::WorkflowRepoScope {
            location: e.location,
            reason: e.reason,
        })?;
    let policy = LaunchPolicy::for_session(session);
    let deferred_directories = !session
        .workspace_exclusion_declarations()
        .map_err(crate::data::error::DataError::from)?
        .is_empty();
    // Same order as `Workflow::repo_scopes`: steps, setup, teardown.
    let step_lists = workflow
        .steps
        .iter()
        .map(|s| s.overlays.as_deref())
        .chain(workflow.setup.iter().map(|e| e.overlays.as_deref()))
        .chain(workflow.teardown.iter().map(|e| e.overlays.as_deref()))
        .map(Some)
        .zip(workflow.repo_scopes().into_iter().map(Some))
        .chain(std::iter::once((None, None)));
    for (step_overlays, scope) in step_lists {
        let collected = session
            .collected_overlays_from(
                cli_typed.to_vec(),
                caller_source,
                workflow.overlays.as_deref(),
                step_overlays.flatten(),
            )
            .map_err(|e| CommandError::WorkflowRepoScope {
                location: scope
                    .as_ref()
                    .map_or_else(|| "overlays".to_string(), |s| s.location.clone()),
                reason: format!("overlay collection failed: {e}"),
            })?;
        policy.require_context_scopes(&collected.context_overlays)?;
        if let (Some(scope), Some(pin)) = (scope, session.project()) {
            let mut checked = collected.clone();
            if deferred_directories {
                // The actual checkout must resolve exclusions before dir()
                // aliases are inspected. ssh() keeps its independent grant.
                checked.directories.clear();
            }
            reject_overlays_into_omitted(pin, &scope, &checked, session.working_dir())?;
            reject_shared_repo_context(session, pin, &scope, &collected)?;
        }
    }
    Ok(())
}

/// Admission form of the shared repository-context refusal: when an entry
/// omits a binding and requests `context(repo)`, no mounted binding may share
/// the omitted one's context store (same origin, or same directory name
/// without a remote). The launch check repeats this with frozen identities.
fn reject_shared_repo_context(
    session: &Session,
    pin: &crate::data::project::ProjectPin,
    scope: &crate::data::workflow_definition::RepoScopeRef<'_>,
    collected: &crate::data::config::overlays::CollectedOverlays,
) -> Result<(), CommandError> {
    use crate::data::config::overlays::ContextScope;
    let Some(repos) = scope.repos else {
        return Ok(());
    };
    if !collected
        .context_overlays
        .iter()
        .any(|c| c.scope == ContextScope::Repo && c.key.is_none())
    {
        return Ok(());
    }
    let resolver = crate::data::fs::context_dirs::ContextDirResolver::from_env(session.env())?;
    let git = crate::engine::git::GitEngine::with_env(session.env().clone());
    // A failed Git configuration probe refuses: reading it as "no origin"
    // would compare path-derived stores and miss a shared one.
    let store = |b: &crate::data::project::PinnedBinding| -> Result<_, CommandError> {
        let remote = git.try_remote_effective_url(&b.host_root, "origin")?;
        Ok(crate::data::fs::path_guard::canonicalize_lenient(
            &resolver.repo_dir(remote.as_deref(), &b.host_root),
        ))
    };
    let mounted = |b: &crate::data::project::PinnedBinding| {
        repos
            .iter()
            .any(|s| s.eq_ignore_ascii_case(b.slug.as_str()))
    };
    for omitted in pin.bindings.iter().filter(|b| !mounted(b)) {
        let omitted_store = store(omitted)?;
        let mut holder = None;
        for b in pin.bindings.iter().filter(|b| mounted(b)) {
            if store(b)? == omitted_store {
                holder = Some(b);
                break;
            }
        }
        if let Some(holder) = holder {
            return Err(CommandError::WorkflowRepoScope {
                location: scope.location.clone(),
                reason: format!(
                    "context(repo): repositories `{}` and `{}` share one repository context \
                     store (same origin or directory name), and this entry omits `{}`; mount \
                     both with `repos`, or give the repositories distinct origins",
                    holder.slug, omitted.slug, omitted.slug
                ),
            });
        }
    }
    Ok(())
}

/// Early form of the engine's no-re-entry check: a `dir()` overlay (from any
/// layer) of an entry with `repos` may not overlap the source root of a
/// binding that entry does not mount. The engine checks the final mount union
/// (run checkouts and Git directories included) again before each create.
pub(super) fn reject_overlays_into_omitted(
    pin: &crate::data::project::ProjectPin,
    scope: &crate::data::workflow_definition::RepoScopeRef<'_>,
    collected: &crate::data::config::overlays::CollectedOverlays,
    cwd: &Path,
) -> Result<(), CommandError> {
    use crate::data::fs::overlay_paths::OverlayPathResolver;
    let Some(repos) = scope.repos else {
        return Ok(());
    };
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    for binding in pin.bindings.iter().filter(|b| {
        !repos
            .iter()
            .any(|s| s.eq_ignore_ascii_case(b.slug.as_str()))
    }) {
        let roots = [binding.host_root.clone(), canonical(&binding.host_root)];
        for overlay in collected
            .directories
            .iter()
            .chain(&collected.ssh_directories)
        {
            // Resolve exactly as the overlay engine will: against the
            // session's working directory, never the process cwd.
            let absolute = OverlayPathResolver::make_absolute_with_cwd(&overlay.host, cwd);
            let hosts = [
                OverlayPathResolver::normalize_lexically(&absolute),
                OverlayPathResolver::canonicalize_lossy(&absolute),
            ];
            if hosts.iter().any(|h| {
                roots
                    .iter()
                    .any(|root| h.starts_with(root) || root.starts_with(h))
            }) {
                return Err(CommandError::WorkflowRepoScope {
                    location: scope.location.clone(),
                    reason: format!(
                        "overlay {} exposes project repository `{}`, which this entry does not mount",
                        overlay.host, binding.slug
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Resolve the invocation's plan from the session pin and the prepared
/// checkouts (worktrees substitute their binding's source at the same stable
/// slug path), then preflight every agent the workflow names. `None` for a
/// Default session.
pub(crate) fn resolve_workflow_plan(
    engines: &Engines,
    session: &Session,
    access: crate::data::workspace::WorkspaceAccess,
    checkouts: &[crate::data::project::RepoCheckout],
    definitions: &crate::command::commands::workflow_admission::AdmittedDefinitions,
) -> Result<Option<Arc<crate::data::project::ResolvedProjectWorkspace>>, CommandError> {
    let Some(plan) = crate::command::project::launch_plan::resolve_launch_plan(
        session,
        engines.runtime.as_ref(),
        &engines.git_engine,
        crate::command::project::launch_plan::LaunchPlanRequest {
            access,
            agent: None,
            other_guest_paths: Vec::new(),
            checkouts,
        },
    )?
    else {
        return Ok(None);
    };
    let engine =
        crate::command::commands::workspace_access::agent_engine_for(access, &engines.agent_engine);
    // Workflow agents run over stdio (workflow admission).
    for (agent, definition) in definitions.iter() {
        crate::command::project::launch_plan::preflight_project_definition(
            &plan,
            &engine,
            session,
            agent,
            definition,
            crate::data::config::agents::LaunchMode::Stdio,
        )?;
    }
    Ok(Some(plan))
}

/// Parse `--overlay` flags once, so every admission check (including the
/// per-entry no-re-entry check) sees the same typed CLI overlays as launch.
pub(crate) fn parse_cli_overlays(
    session: &Session,
    overlays: &[String],
) -> Result<Vec<TypedOverlay>, CommandError> {
    let mut cli_typed = Vec::new();
    for spec in overlays {
        cli_typed.extend(
            parse_overlay_list_with_env(spec, session.env()).map_err(|reason| {
                CommandError::InvalidOverlaySpec {
                    spec: spec.clone(),
                    reason,
                }
            })?,
        );
    }
    Ok(cli_typed)
}

/// The distinct agents a workflow launches, from its admitted agents.
pub(crate) fn workflow_launch_agents(
    agents: &[crate::command::commands::workflow_admission::WorkflowAgent],
) -> Vec<crate::data::session::AgentName> {
    let mut out: Vec<crate::data::session::AgentName> = Vec::new();
    for a in agents {
        if !out.contains(&a.agent) {
            out.push(a.agent.clone());
        }
    }
    out
}

/// The guest path of a host file inside one of the plan's repositories, at
/// its stable `/workspace/repos/<slug>` destination. Original roots and run
/// checkouts both map, so a work item read from the invoking checkout is
/// found in its worktree at the same relative path.
pub fn project_guest_path(
    plan: &crate::data::project::ResolvedProjectWorkspace,
    host: &Path,
) -> Option<PathBuf> {
    plan.repos().iter().find_map(|repo| {
        [&repo.host_path, &repo.original_root]
            .into_iter()
            .find_map(|root| host.strip_prefix(root).ok())
            .map(|relative| repo.guest_path.join(relative))
    })
}

/// Primary prerequisite inference must never acquire a credential for an
/// explicit secondary action. Its separate admission is evaluated per binding.
pub(crate) fn primary_prerequisite_workflow(workflow: &Workflow, session: &Session) -> Workflow {
    let mut primary = workflow.clone();
    if let Some(pin) = session.project() {
        for entry in &mut primary.teardown {
            if !matches!(
                entry.step,
                crate::data::workflow_definition::TeardownStep::PushBranch { .. }
                    | crate::data::workflow_definition::TeardownStep::CreatePullRequest { .. }
            ) {
                continue;
            }
            let selector = entry.repo.as_ref().map_or(
                crate::data::project::publication::BoundRepoSelector::Primary,
                |slug| crate::data::project::publication::BoundRepoSelector::Slug(slug.clone()),
            );
            if crate::command::project::publication::resolve_selector(pin, &selector)
                != Some(pin.primary)
            {
                entry.step = crate::data::workflow_definition::TeardownStep::RunShell {
                    command: String::new(),
                    env: None,
                };
                entry.publication = None;
            }
        }
    }
    primary
}
