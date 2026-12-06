//! `ChatCommand` — freeform chat with the configured agent.

use async_trait::async_trait;

use crate::command::commands::Command;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::{launch_session, SessionLaunch, SessionLaunchFrontend};
use crate::data::session::Session;

mod flags;
pub use flags::ChatCommandFlags;

pub type ChatOutcome = crate::command::launch::SessionLaunchOutcome;

pub struct ChatCommand {
    admitted_project: Option<Box<crate::command::worker::project::AdmittedProjectJob>>,
    profile_request: super::launch_policy::settings_profile::ProfileRequest,
    flags: ChatCommandFlags,
    engines: Engines,
    session: Session,
    /// `--read-only-workspace` (WI 0070); a read-only lease engine adds to it.
    workspace_access: crate::data::workspace::WorkspaceAccess,
    /// The command's cancellation (daemon cancel, foreground interrupt).
    cancel: tokio_util::sync::CancellationToken,
}

impl ChatCommand {
    pub fn new(flags: ChatCommandFlags, engines: Engines, session: Session) -> Self {
        Self {
            admitted_project: None,
            cancel: Default::default(),
            profile_request: Default::default(),
            flags,
            engines,
            session,
            workspace_access: Default::default(),
        }
    }

    /// Mount the workspace read-only for this chat (`--read-only-workspace`).
    pub fn with_workspace_access(
        mut self,
        access: crate::data::workspace::WorkspaceAccess,
    ) -> Self {
        self.workspace_access = access;
        self
    }

    pub fn with_profile(
        mut self,
        request: super::launch_policy::settings_profile::ProfileRequest,
    ) -> Self {
        self.profile_request = request;
        self
    }

    pub fn with_cancellation(mut self, cancel: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Consume the target admission so its leases span queue wait and execution.
    pub fn with_admitted_project(
        mut self,
        admitted: crate::command::worker::project::AdmittedProjectJob,
    ) -> Self {
        self.session = admitted.session.clone();
        self.admitted_project = Some(Box::new(admitted));
        self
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
        let intent = SessionLaunch::from_flags(
            &["chat"],
            self.flags,
            self.profile_request,
            self.workspace_access,
            self.admitted_project,
        );
        launch_session(
            &self.engines,
            self.session,
            intent,
            self.cancel,
            frontend.as_mut(),
        )
        .await
    }
}
