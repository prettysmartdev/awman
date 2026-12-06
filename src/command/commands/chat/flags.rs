//! Catalogue input adapter for `chat`, which takes exactly the shared
//! prompted-session flags.

use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::command::launch::SessionLaunchFlags;

impl super::ChatCommand {
    /// Construct from the catalogue-resolved input (WI 0113 F-10).
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        Ok(Self::new(
            SessionLaunchFlags::from_context(ctx)?,
            ctx.engines.clone(),
            ctx.session.clone(),
        ))
    }
}
