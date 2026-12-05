//! `ExecPromptCommand` — one-shot prompt injection.

use async_trait::async_trait;
use serde::Serialize;

use crate::command::commands::launch_policy::ModeRequest;
use crate::command::commands::Command;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::{launch_session, SessionLaunch, SessionLaunchFrontend};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::Session;

mod flags;

pub use flags::ExecPromptCommandFlags;

#[derive(Debug, Clone, Serialize)]
pub struct ExecPromptOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation: Option<crate::data::automation_records::CommandAutomationResult>,
    /// The last accepted turn's native-confirmed answer (automation only).
    #[serde(skip)]
    pub automation_final_message: Option<String>,
    pub agent: Option<String>,
    pub exit_code: Option<i32>,
}

/// `exec prompt`'s frontend: the shared prompted-session launch surface.
pub trait ExecPromptCommandFrontend: SessionLaunchFrontend {}

/// Build the final prompt string by combining an optional user-provided text
/// and optional resolved work item content. Content is prompt data only.
pub(crate) fn build_prompt_string(
    user_prompt: Option<&str>,
    work_item_content: Option<&str>,
) -> Option<String> {
    let user_prompt = user_prompt.filter(|p| !p.trim().is_empty());
    let work_item_content = work_item_content.filter(|p| !p.trim().is_empty());
    match (user_prompt, work_item_content) {
        (Some(user), Some(issue)) => Some(format!("{user}\n\n{issue}")),
        (Some(user), None) => Some(user.to_string()),
        // The prompt is the agent CLI's last positional argument. Work item
        // text comes from the repository, so it must never be parsed as an
        // option (`--dangerously-skip-permissions`, `--flag=value`).
        (None, Some(issue)) if issue.starts_with('-') => Some(format!("Work item:\n\n{issue}")),
        (None, Some(issue)) => Some(issue.to_string()),
        (None, None) => None,
    }
}

pub struct ExecPromptCommand {
    admitted_project: Option<Box<crate::command::worker::project::AdmittedProjectJob>>,
    profile_request: super::launch_policy::settings_profile::ProfileRequest,
    flags: ExecPromptCommandFlags,
    engines: Engines,
    session: Session,
    /// Fired by an external cancel (the API's `POST /v1/worker/commands/{id}/cancel`).
    /// Never fired for the CLI or the TUI, which never install one.
    cancel: tokio_util::sync::CancellationToken,
    /// The host directory mounted read-write at `/awman/output` (WI 0137
    /// §3). Set only under the API; cleared at the start of every run, since
    /// a restarted `exec prompt` reruns from scratch.
    output_dir: Option<std::path::PathBuf>,
    /// `--read-only-workspace` (WI 0152). A pulled lease's read-only engine
    /// makes the launch read-only whatever this says.
    workspace_access: crate::data::workspace::WorkspaceAccess,
    /// `--prerequisite-identity` (the only prerequisite a prompt takes).
    prerequisites: crate::data::config::flags::PrerequisiteFlags,
}

impl ExecPromptCommand {
    pub fn new(flags: ExecPromptCommandFlags, engines: Engines, session: Session) -> Self {
        Self {
            admitted_project: None,
            profile_request: Default::default(),
            flags,
            engines,
            session,
            cancel: tokio_util::sync::CancellationToken::new(),
            output_dir: None,
            workspace_access: Default::default(),
            prerequisites: Default::default(),
        }
    }

    /// Grant the flag-selected git identity to the agent container.
    pub fn with_prerequisites(
        mut self,
        prerequisites: crate::data::config::flags::PrerequisiteFlags,
    ) -> Self {
        self.prerequisites = prerequisites;
        self
    }

    /// Mount the workspace read-only (`--read-only-workspace`, WI 0152).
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

    /// Observe `token`: once it fires the agent container is stopped and the
    /// command ends with exit code 130.
    pub fn with_cancellation(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = token;
        self
    }

    /// Mount `dir` at `/awman/output` into the agent container (WI 0137 §3).
    pub fn with_output_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.output_dir = dir;
        self
    }

    pub fn with_profile(
        mut self,
        request: super::launch_policy::settings_profile::ProfileRequest,
    ) -> Self {
        self.profile_request = request;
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

    pub fn flags(&self) -> &ExecPromptCommandFlags {
        &self.flags
    }
}

#[async_trait]
impl Command for ExecPromptCommand {
    type Frontend = Box<dyn ExecPromptCommandFrontend>;
    type Outcome = ExecPromptOutcome;

    /// Resolve the task, then launch through the shared pipeline
    /// (design.md "Agent launch pipeline").
    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let command = &["exec", "prompt"];
        if self.session.inline_work_item().is_none() {
            flags::require_task(
                self.flags.prompt.as_deref(),
                self.flags.work_item.as_deref(),
                command,
            )?;
        }
        // Resolve --work-item through the shared resolver (WI 0147). Any
        // failure is a hard error before a container starts; the resolver
        // reports the source and title itself.
        let work_item = crate::command::work_item::WorkItemResolver::new(
            self.session.clone(),
            std::sync::Arc::clone(&self.engines.git_engine),
        )
        .resolve(self.flags.work_item.as_deref(), &mut *frontend)
        .await
        .map_err(|e| {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("exec prompt: failed to resolve work item: {e}"),
            });
            CommandError::from(e)
        })?;
        let task = build_prompt_string(
            self.flags.prompt.as_deref(),
            work_item.as_ref().map(|item| item.content.as_str()),
        )
        .ok_or_else(|| flags::require_task(None, None, command).unwrap_err())?;

        let flags = self.flags;
        let intent = SessionLaunch {
            label: "exec prompt",
            command,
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
            task: Some(task),
            output_dir: self.output_dir,
            prerequisites: self.prerequisites,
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
        Ok(ExecPromptOutcome {
            automation: outcome.automation,
            automation_final_message: outcome.automation_final_message,
            agent: outcome.agent,
            exit_code: outcome.exit_code,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::build_prompt_string;

    #[test]
    fn work_item_text_alone_never_starts_with_an_option_dash() {
        for content in ["--dangerously-skip-permissions", "-p=x\nrest"] {
            let prompt = build_prompt_string(None, Some(content)).unwrap();
            assert!(!prompt.starts_with('-'), "{prompt:?}");
            assert!(prompt.ends_with(content));
        }
        assert_eq!(
            build_prompt_string(None, Some("# Title\n\nbody")).as_deref(),
            Some("# Title\n\nbody")
        );
        assert_eq!(
            build_prompt_string(Some("do it"), Some("-x")).as_deref(),
            Some("do it\n\n-x")
        );
    }
}
