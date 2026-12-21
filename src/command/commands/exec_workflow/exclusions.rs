//! Preflight the complete known workflow mount selection before setup runs.
use super::*;
use crate::data::workspace::{WorkspaceAccess, WorkspaceExclusionMount};

pub(super) struct Preflight<'a> {
    pub engines: &'a Engines,
    pub session: &'a Session,
    pub workflow: &'a Workflow,
    pub plan: Option<&'a Arc<crate::data::project::ResolvedProjectWorkspace>>,
    pub default_root: &'a Path,
    pub access: crate::command::commands::workflow_admission::WorkflowAccess,
    pub cli: &'a [TypedOverlay],
    pub caller_source: crate::data::config::overlays::OverlaySource,
}

pub(super) fn preflight(
    request: Preflight<'_>,
    sink: &mut dyn UserMessageSink,
) -> Result<(), CommandError> {
    let Preflight {
        engines,
        session,
        workflow,
        plan,
        default_root,
        access,
        cli,
        caller_source,
    } = request;
    let invoker = engines.agent_engine.workspace_exclusion_session(session);
    if invoker
        .workspace_exclusion_declarations()
        .map_err(crate::data::error::DataError::from)?
        .is_empty()
    {
        return Ok(());
    }
    let scopes = workflow.repo_scopes();
    let lists = workflow
        .steps
        .iter()
        .map(|s| s.overlays.as_deref())
        .chain(workflow.setup.iter().map(|s| s.overlays.as_deref()))
        .chain(workflow.teardown.iter().map(|s| s.overlays.as_deref()));
    for (index, (scope, overlays)) in scopes.iter().zip(lists).enumerate() {
        let is_agent = index < workflow.steps.len();
        let selected_access = if is_agent {
            access.step(&workflow.steps[index])
        } else {
            access.plan()
        };
        let (selected, _) =
            super::factory::step_project_view(plan, scope.repo, scope.repos, selected_access)?;
        if let Some(plan) = &selected {
            plan.verify_sources().map_err(EngineError::from)?;
        }
        let mounts = selected.map_or_else(
            || {
                let guest = if is_agent || cfg!(windows) {
                    Path::new(crate::data::workspace::WORKSPACE_GUEST_PATH)
                } else {
                    default_root
                };
                vec![WorkspaceExclusionMount::default_mount(
                    default_root,
                    guest,
                    if is_agent {
                        selected_access
                    } else {
                        WorkspaceAccess::ReadWrite
                    },
                )]
            },
            |plan| plan.exclusion_mounts(),
        );
        let collected = invoker.collected_overlays_from(
            cli.to_vec(),
            caller_source,
            if is_agent {
                workflow.overlays.as_deref()
            } else {
                None
            },
            overlays,
        )?;
        let resolution = engines.agent_engine.resolve_workspace_exclusions(
            session,
            &mounts,
            &collected.declarations,
        )?;
        if let Some(pin) = session.project() {
            let mut surviving = collected.clone();
            resolution.retain_surviving(&mut surviving.directories, invoker.working_dir());
            if let Err(error) = super::project::reject_overlays_into_omitted(
                pin,
                scope,
                &surviving,
                invoker.working_dir(),
            ) {
                resolution.report_warnings(sink);
                return Err(error);
            }
        }
        if let Err(error) = engines
            .agent_engine
            .require_workspace_exclusions(&resolution)
        {
            resolution.report_warnings(sink);
            return Err(error.into());
        }
    }
    // Remediation/leader agents select all bindings and inherit workflow overlays.
    if workflow.setup.iter().any(|s| s.on_failure.is_some())
        || workflow.teardown.iter().any(|s| s.on_failure.is_some())
    {
        let (selected, _) = super::factory::step_project_view(plan, None, None, access.agent())?;
        if let Some(plan) = &selected {
            plan.verify_sources().map_err(EngineError::from)?;
        }
        let mounts = selected.map_or_else(
            || {
                vec![WorkspaceExclusionMount::default_mount(
                    default_root,
                    crate::data::workspace::WORKSPACE_GUEST_PATH,
                    access.agent(),
                )]
            },
            |plan| plan.exclusion_mounts(),
        );
        let collected = invoker.collected_overlays_from(
            cli.to_vec(),
            caller_source,
            workflow.overlays.as_deref(),
            None,
        )?;
        let resolution = engines.agent_engine.resolve_workspace_exclusions(
            session,
            &mounts,
            &collected.declarations,
        )?;
        if let Err(error) = engines
            .agent_engine
            .require_workspace_exclusions(&resolution)
        {
            resolution.report_warnings(sink);
            return Err(error.into());
        }
    }
    Ok(())
}
