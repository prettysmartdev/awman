//! `ChatCommand` — freeform chat with the configured agent.

use async_trait::async_trait;
use serde::Serialize;

use crate::command::commands::launch_policy::ModeRequest;
use crate::command::commands::Command;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::{launch_session, SessionLaunch, SessionLaunchFrontend};
use crate::data::session::Session;

mod flags;
pub(crate) mod project_launch;
pub use flags::ChatCommandFlags;

#[derive(Debug, Clone, Serialize)]
pub struct ChatOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation: Option<crate::data::automation_records::CommandAutomationResult>,
    /// The last accepted turn's native-confirmed answer (automation only).
    #[serde(skip)]
    pub automation_final_message: Option<String>,
    pub agent: Option<String>,
    pub exit_code: Option<i32>,
}

/// `chat`'s frontend: the shared prompted-session launch surface.
pub trait ChatCommandFrontend: SessionLaunchFrontend {}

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

    pub fn workspace_access(&self) -> crate::data::workspace::WorkspaceAccess {
        self.workspace_access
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

    pub fn flags(&self) -> &ChatCommandFlags {
        &self.flags
    }
}

#[async_trait]
impl Command for ChatCommand {
    type Frontend = Box<dyn ChatCommandFrontend>;
    type Outcome = ChatOutcome;

    /// A blank conversation through the shared launch pipeline
    /// (design.md "Agent launch pipeline").
    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let flags = self.flags;
        let intent = SessionLaunch {
            label: "chat",
            command: &["chat"],
            agent: flags.agent,
            model: flags.model,
            agent_flags: flags.agent_flags,
            launch_mode: flags.launch_mode,
            plan: flags.plan,
            yolo: ModeRequest {
                value: flags.yolo,
                explicit: flags.yolo_authorized,
            },
            auto: ModeRequest {
                value: flags.auto,
                explicit: flags.auto_explicit,
            },
            workspace_access: self.workspace_access,
            allow_docker: flags.allow_docker,
            non_interactive: flags.non_interactive,
            automation: flags.automation,
            overlays: flags.overlay,
            worktree: flags.session_worktree,
            profile: self.profile_request,
            task: None,
            output_dir: None,
            prerequisites: Default::default(),
            admitted_project: self.admitted_project,
        };
        let outcome = launch_session(
            &self.engines,
            self.session,
            intent,
            self.cancel,
            frontend.as_mut(),
        )
        .await?;
        Ok(ChatOutcome {
            automation: outcome.automation,
            automation_final_message: outcome.automation_final_message,
            agent: outcome.agent,
            exit_code: outcome.exit_code,
        })
    }
}
