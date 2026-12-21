//! Launch-time workspace resolution, shared by agent and phase callers.
use super::{AgentEngine, AgentRunOptions};
use crate::data::config::overlays::{OverlayOrigin, OverlaySource, SourcedOverlay, TypedOverlay};
use crate::data::session::{AgentName, Session};
use crate::data::workspace::{
    resolve_workspace_exclusions, WorkspaceAccess, WorkspaceExclusionMount,
    WorkspaceExclusionRequest, WorkspaceExclusionResolution,
};
use crate::engine::error::EngineError;

impl AgentEngine {
    /// Keep the invoking layers and overlay path base through checkout changes.
    pub fn with_workspace_exclusion_session(mut self, session: Session) -> Self {
        self.exclusion_session = Some(session);
        self
    }

    pub fn workspace_exclusion_session<'a>(&'a self, session: &'a Session) -> &'a Session {
        self.exclusion_session.as_ref().unwrap_or(session)
    }

    /// Overlay precedence is unchanged when the invocation has no rules.
    pub(crate) fn workspace_overlay_session<'a>(&'a self, session: &'a Session) -> &'a Session {
        let invoker = self.workspace_exclusion_session(session);
        if invoker
            .workspace_exclusion_declarations()
            .is_ok_and(|d| d.is_empty())
        {
            session
        } else {
            invoker
        }
    }

    /// Resolve against the exact selected mounts, before overlays are inspected.
    pub fn resolve_workspace_exclusions(
        &self,
        session: &Session,
        mounts: &[WorkspaceExclusionMount],
        overlays: &[SourcedOverlay],
    ) -> Result<WorkspaceExclusionResolution, EngineError> {
        let invoker = self.workspace_exclusion_session(session);
        let declarations = invoker
            .workspace_exclusion_declarations()
            .map_err(crate::data::error::DataError::from)?;
        if !declarations.is_empty() {
            for mount in mounts.iter().filter(|mount| mount.binding().is_none()) {
                super::check_workspace_authority(session, mount.host_root())?;
            }
        }
        Ok(resolve_workspace_exclusions(WorkspaceExclusionRequest {
            declarations: &declarations,
            mounts,
            overlays,
            invoking_cwd: invoker.working_dir(),
        })
        .map_err(crate::data::error::DataError::from)?)
    }

    pub fn agent_workspace_exclusions(
        &self,
        session: &Session,
        agent: &AgentName,
        run: &AgentRunOptions,
    ) -> Result<WorkspaceExclusionResolution, EngineError> {
        if self
            .workspace_exclusion_session(session)
            .workspace_exclusion_declarations()
            .map_err(crate::data::error::DataError::from)?
            .is_empty()
        {
            return Ok(WorkspaceExclusionResolution::default());
        }
        let mounts = match self.project_view_for(session, agent, run)? {
            Some(view) => view.exclusion_mounts(),
            None => {
                super::check_workspace_authority(session, session.git_root())?;
                vec![WorkspaceExclusionMount::default_mount(
                    session.git_root(),
                    crate::data::workspace::WORKSPACE_GUEST_PATH,
                    if self.read_only_workspace {
                        WorkspaceAccess::ReadOnly
                    } else {
                        WorkspaceAccess::ReadWrite
                    },
                )]
            }
        };
        let mut overlays = run.overlay_declarations.clone();
        // Direct engine callers may supply untyped mappings. They carry no
        // explicit launch authority; never infer a CLI override from them.
        for directory in &run.directory_overlays {
            if !overlays
                .iter()
                .any(|s| matches!(&s.overlay, TypedOverlay::Directory(d) if d == directory))
            {
                overlays.push(SourcedOverlay {
                    overlay: TypedOverlay::Directory(directory.clone()),
                    sources: vec![OverlayOrigin {
                        source: OverlaySource::Unknown,
                        binding: None,
                        file: None,
                    }],
                });
            }
        }
        self.resolve_workspace_exclusions(session, &mounts, &overlays)
    }

    pub fn require_workspace_exclusions(
        &self,
        resolution: &WorkspaceExclusionResolution,
    ) -> Result<(), EngineError> {
        self.runtime
            .capabilities()
            .require_workspace_exclusions(resolution.plans(), self.runtime.runtime_name())
            .map_err(|error| {
                EngineError::Config(format!(
                    "{error}; {}",
                    resolution
                        .plans()
                        .iter()
                        .flat_map(|plan| {
                            plan.targets().iter().map(move |target| {
                                format!(
                                    "{} path '{}' ({}, binding {})",
                                    target.kind().key(),
                                    target.relative(),
                                    target
                                        .sources()
                                        .iter()
                                        .map(ToString::to_string)
                                        .collect::<Vec<_>>()
                                        .join("; "),
                                    plan.binding().map_or_else(
                                        || "Default".to_owned(),
                                        |binding| binding.to_string()
                                    )
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                ))
            })
    }
}
