//! Catalogue input adapter and flags for `chat`.

use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;

/// `chat` takes exactly the shared prompted-session flags.
pub type ChatCommandFlags = crate::command::launch::SessionLaunchFlags;

impl super::ChatCommand {
    /// Construct from the catalogue-resolved input (WI 0113 F-10).
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        crate::command::project::admission::require_direct_job_admission(ctx)?;
        Ok(Self::new(
            ChatCommandFlags::from_context(ctx)?,
            ctx.engines.clone(),
            ctx.session.clone(),
        )
        .with_cancellation(ctx.cancel.clone())
        .with_profile(crate::command::commands::launch_policy::settings_profile::ProfileRequest::from_context(ctx)?)
        .with_workspace_access(crate::data::workspace::WorkspaceAccess::from_read_only(
            ctx.flags
                .bool(crate::data::workspace::READ_ONLY_WORKSPACE_FLAG),
        )))
    }
}
