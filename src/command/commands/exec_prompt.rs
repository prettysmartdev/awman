//! `ExecPromptCommand` — one-shot prompt injection.

use async_trait::async_trait;

use crate::command::commands::Command;
use crate::command::dispatch::Engines;
use crate::command::error::CommandError;
use crate::command::launch::{launch_session, SessionLaunch, SessionLaunchFrontend};
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::session::Session;

mod flags;

pub use flags::ExecPromptCommandFlags;

pub type ExecPromptOutcome = crate::command::launch::SessionLaunchOutcome;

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
    flags: ExecPromptCommandFlags,
    engines: Engines,
    session: Session,
    /// A queued project job's admission: its leases span queue wait and
    /// execution.
    admitted_project: Option<std::sync::Arc<crate::command::worker::project::AdmittedProjectJob>>,
}

impl ExecPromptCommand {
    pub fn new(flags: ExecPromptCommandFlags, engines: Engines, session: Session) -> Self {
        Self {
            flags,
            engines,
            session,
            admitted_project: None,
        }
    }

    /// Run a queued project job in the session it was admitted for.
    pub fn with_admitted_project(
        mut self,
        admitted: crate::command::worker::project::AdmittedProjectJob,
    ) -> Self {
        self.session = admitted.session.clone();
        self.admitted_project = Some(std::sync::Arc::new(admitted));
        self
    }
}

#[async_trait]
impl Command for ExecPromptCommand {
    type Frontend = Box<dyn SessionLaunchFrontend>;
    type Outcome = ExecPromptOutcome;

    /// Resolve the task, then launch through the shared pipeline
    /// (design.md "Agent launch pipeline").
    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let command = &["exec", "prompt"];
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
        .ok_or_else(|| flags::missing_task(command))?;

        let intent = SessionLaunch {
            task: Some(task),
            output_dir: self.flags.output_dir,
            prerequisites: self.flags.prerequisites,
            admitted_project: self.admitted_project,
            ..SessionLaunch::new(command, self.flags.session)
        };
        launch_session(&self.engines, self.session, intent, frontend.as_mut()).await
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
