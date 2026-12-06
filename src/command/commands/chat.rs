//! `ChatCommand` — freeform chat with the configured agent.

use async_trait::async_trait;

use crate::command::commands::Command;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::{
    launch_session, SessionLaunch, SessionLaunchFlags, SessionLaunchFrontend,
};
use crate::data::session::Session;

mod flags;

pub type ChatOutcome = crate::command::launch::SessionLaunchOutcome;

pub struct ChatCommand {
    flags: SessionLaunchFlags,
    engines: Engines,
    session: Session,
}

impl ChatCommand {
    pub fn new(flags: SessionLaunchFlags, engines: Engines, session: Session) -> Self {
        Self {
            flags,
            engines,
            session,
        }
    }
}

#[async_trait]
impl Command for ChatCommand {
    type Frontend = Box<dyn SessionLaunchFrontend>;
    type Outcome = ChatOutcome;

    /// A blank conversation through the shared launch pipeline
    /// (design.md "Agent launch pipeline").
    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        launch_session(
            &self.engines,
            self.session,
            SessionLaunch::new(&["chat"], self.flags),
            frontend.as_mut(),
        )
        .await
    }
}
