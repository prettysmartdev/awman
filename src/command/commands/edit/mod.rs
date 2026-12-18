//! `EditCommand` — `edit spec|workflow|skill|agent`.

use async_trait::async_trait;

use crate::command::commands::launch_policy::ModeRequest;
use crate::command::commands::Command;
use crate::command::dispatch::{BuildContext, Engines};
use crate::command::error::CommandError;
use crate::command::launch::LaunchReportFrontend;
use crate::command::project::authoring::{AuthoringModes, AuthoringRequest};
use crate::data::message::{MessageLevel, UserMessage, UserMessageSink};
use crate::data::session::Session;
use crate::engine::agent::AgentRunOptions;

#[derive(Debug, Clone, Default)]
pub struct EditCommonFlags {
    pub reference: String,
    pub amend: bool,
    pub headless: bool,
    pub prompt: Option<String>,
    pub json: bool,
    pub allow_docker: bool,
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub overlays: Vec<String>,
    pub agent_flags: Option<Vec<String>>,
}

impl EditCommonFlags {
    /// What this edit asks of the authoring admission and policy step.
    pub(crate) fn authoring_request<'a>(
        &'a self,
        label: &'a str,
        other_guest_paths: Vec<std::path::PathBuf>,
        writes_workspace: bool,
    ) -> AuthoringRequest<'a> {
        AuthoringRequest {
            label,
            agent: &self.agent,
            other_guest_paths,
            writes_workspace,
            modes: AuthoringModes {
                yolo: self.yolo,
                auto: self.auto,
                allow_docker: self.allow_docker,
                non_interactive: self.headless,
                model_requested: self.model.is_some(),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct EditSpecFlags {
    pub common: EditCommonFlags,
}

#[derive(Debug, Clone)]
pub struct EditArtifactFlags {
    pub common: EditCommonFlags,
    pub global: bool,
}

#[derive(Debug, Clone)]
pub enum EditSubcommand {
    Spec(EditSpecFlags),
    Workflow(EditArtifactFlags),
    Skill(EditArtifactFlags),
    Agent(EditArtifactFlags),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditKind {
    Spec,
    Workflow,
    Skill,
    Agent,
}

impl EditKind {
    pub const ALL: [EditKind; 4] = [Self::Spec, Self::Workflow, Self::Skill, Self::Agent];
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Spec => "spec",
            Self::Workflow => "workflow",
            Self::Skill => "skill",
            Self::Agent => "agent",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Spec => "edit spec",
            Self::Workflow => "edit workflow",
            Self::Skill => "edit skill",
            Self::Agent => "edit agent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "scope", rename_all = "lowercase")]
pub enum EditScope {
    Local,
    Remote { provider: String },
    Repo,
    Global,
    Library { slug: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditFileRole {
    Primary,
    Companion,
    Supporting,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditFile {
    pub host_path: std::path::PathBuf,
    pub container_path: String,
    pub role: EditFileRole,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "strategy", rename_all = "kebab-case")]
pub enum EditPersistence {
    InPlace,
    Staged {
        stage_dir: std::path::PathBuf,
    },
    RemoteDraft {
        draft_path: std::path::PathBuf,
        issue_url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EditTarget {
    pub kind: EditKind,
    pub identity: String,
    pub scope: EditScope,
    pub persistence: EditPersistence,
    pub files: Vec<EditFile>,
    pub bundle_dir: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EditOutcome {
    pub target: EditTarget,
    pub amend: bool,
    pub headless: bool,
    pub changed: Vec<String>,
    pub notices: Vec<String>,
}

impl EditOutcome {
    /// Human-readable success summary shared by the CLI and TUI.
    pub fn render(&self) -> String {
        let persistence = match &self.target.persistence {
            EditPersistence::InPlace => "in place".to_string(),
            EditPersistence::Staged { .. } => "from a staged draft".to_string(),
            EditPersistence::RemoteDraft { issue_url, .. } => {
                format!("on the tracker ({issue_url})")
            }
        };
        let mut lines = vec![format!(
            "Edited {} '{}' {}.",
            self.target.kind.as_str(),
            self.target.identity,
            persistence
        )];
        if self.changed.is_empty() {
            lines.push("No changes were saved.".to_string());
        } else {
            lines.push("Changed:".to_string());
            lines.extend(self.changed.iter().map(|path| format!("  {path}")));
        }
        lines.extend(self.notices.iter().map(|notice| format!("Note: {notice}")));
        lines.join("\n")
    }
}

#[derive(Debug, Clone, Default)]
pub struct SaveSummary {
    pub changed: Vec<String>,
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveFailure {
    pub message: String,
    pub retained: Vec<std::path::PathBuf>,
    pub published: Vec<std::path::PathBuf>,
}

/// Why an edit's agent session did not succeed.
#[derive(Debug, thiserror::Error)]
pub enum EditExecutionFailure {
    #[error("agent exited with code {0}")]
    Exited(i32),
    /// Waiting for the started agent failed.
    #[error("failed to wait for the agent: {0}")]
    Wait(#[source] crate::engine::error::EngineError),
}

#[derive(Debug)]
pub struct EditSessionFailure {
    pub execution: Option<EditExecutionFailure>,
    pub save: Option<SaveFailure>,
    pub changed: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum EditError {
    #[error("{0}")]
    Target(String),
    /// The current-directory mount was chosen for a command that writes
    /// through the repository mount.
    #[error(
        "{command} needs the repository mount, but the current-directory mount was selected; \
         run it again and choose to mount the Git root {}, or run it from there",
        git_root.display()
    )]
    RepositoryMountRequired {
        command: String,
        git_root: std::path::PathBuf,
    },
    #[error("{}", render_session_failure(.0))]
    Session(Box<EditSessionFailure>),
    /// A work-item authoring agent (`new spec`) exited unsuccessfully. A
    /// local work item it worked on stays at `kept`.
    #[error(
        "{command}: agent exited with code {exit_code}{}",
        kept.as_ref().map(|path| format!("; work item kept at {}", path.display())).unwrap_or_default()
    )]
    AgentExited {
        command: String,
        exit_code: i32,
        kept: Option<std::path::PathBuf>,
    },
    /// The agent exited successfully but left the work item at `path` blank.
    #[error("{command}: agent left a blank work item at {}", path.display())]
    BlankWorkItem {
        command: String,
        path: std::path::PathBuf,
    },
}

fn render_session_failure(failure: &EditSessionFailure) -> String {
    let mut reasons = Vec::new();
    if let Some(execution) = &failure.execution {
        reasons.push(execution.to_string());
    }
    if let Some(save) = &failure.save {
        reasons.push(format!("saving failed: {}", save.message));
    }
    if reasons.is_empty() {
        String::new()
    } else {
        format!(": {}", reasons.join("; "))
    }
}

pub fn conclude(
    label: &str,
    target: EditTarget,
    flags: &EditCommonFlags,
    execution: Result<i32, crate::engine::error::EngineError>,
    save: Result<SaveSummary, SaveFailure>,
    sink: &mut dyn UserMessageSink,
) -> Result<EditOutcome, CommandError> {
    let execution = match execution {
        Ok(0) => None,
        Ok(code) => Some(EditExecutionFailure::Exited(code)),
        Err(error) => Some(EditExecutionFailure::Wait(error)),
    };
    match save {
        Ok(summary) if execution.is_none() => Ok(EditOutcome {
            target,
            amend: flags.amend,
            headless: flags.headless,
            changed: summary.changed,
            notices: summary.notices,
        }),
        Ok(summary) => {
            let execution = execution.expect("guard above checked execution failure");
            sink.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("{label}: {execution}"),
            });
            Err(EditError::Session(Box::new(EditSessionFailure {
                execution: Some(execution),
                save: None,
                changed: summary.changed,
            }))
            .into())
        }
        Err(failure) => {
            let changed = failure
                .published
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            if let Some(execution) = &execution {
                sink.write_message(UserMessage {
                    level: MessageLevel::Error,
                    text: format!("{label}: {execution}"),
                });
            }
            sink.write_message(UserMessage {
                level: MessageLevel::Error,
                text: format!("{label}: saving failed: {}", failure.message),
            });
            Err(EditError::Session(Box::new(EditSessionFailure {
                execution,
                save: Some(failure),
                changed,
            }))
            .into())
        }
    }
}

pub trait EditCommandFrontend: LaunchReportFrontend + Send + Sync {
    fn show_edit_outcome(&mut self, _outcome: &EditOutcome) {}
}

pub struct EditCommand {
    pub(crate) creating: bool,
    sub: EditSubcommand,
    engines: Engines,
    session: Session,
    cancel: tokio_util::sync::CancellationToken,
}

impl EditCommand {
    pub fn new(sub: EditSubcommand, engines: Engines, session: Session) -> Self {
        Self {
            creating: false,
            sub,
            engines,
            session,
            cancel: tokio_util::sync::CancellationToken::new(),
        }
    }
    pub fn with_cancellation(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = token;
        self
    }

    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let reference = ctx.args.require("ref")?;
        let command: Vec<String> = ctx.path().iter().map(|part| (*part).to_string()).collect();
        let prompt = ctx.flags.string("prompt").and_then(|value| {
            let value = value.trim().to_string();
            (!value.is_empty()).then_some(value)
        });
        let common = EditCommonFlags {
            reference,
            amend: ctx.flags.bool("amend"),
            headless: ctx.flags.bool("headless"),
            prompt,
            json: ctx.flags.bool("json"),
            allow_docker: crate::command::commands::launch_policy::effective_docker_grant(
                &ctx.session,
                ctx.flags.strs("overlay"),
            )?,
            yolo: ModeRequest::from_flags(ctx, "yolo"),
            auto: ModeRequest::from_flags(ctx, "auto"),
            agent: ctx.flags.string("agent"),
            model: ctx.flags.string("model"),
            overlays: ctx.flags.strs("overlay").to_vec(),
            agent_flags: ctx
                .flags
                .supplied("agent-flag")
                .then(|| ctx.flags.strs("agent-flag").to_vec()),
        };
        if common.headless && !common.amend && common.prompt.is_none() {
            return Err(CommandError::InvalidFlagValue {
                command,
                flag: "prompt".into(),
                reason: "a headless edit needs --prompt <text> (or --amend)".into(),
            });
        }
        let sub = match ctx.caller.leaf() {
            "spec" => EditSubcommand::Spec(EditSpecFlags { common }),
            "workflow" => EditSubcommand::Workflow(EditArtifactFlags {
                common,
                global: ctx.flags.bool("global"),
            }),
            "skill" => EditSubcommand::Skill(EditArtifactFlags {
                common,
                global: ctx.flags.bool("global"),
            }),
            "agent" => EditSubcommand::Agent(EditArtifactFlags {
                common,
                global: ctx.flags.bool("global"),
            }),
            _ => return Err(CommandError::unknown_command(&ctx.path())),
        };
        Ok(Self::new(sub, ctx.engines.clone(), ctx.session.clone())
            .with_cancellation(ctx.cancel.clone()))
    }

    pub fn subcommand(&self) -> &EditSubcommand {
        &self.sub
    }
    pub(crate) fn engines(&self) -> &Engines {
        &self.engines
    }
    pub(crate) fn session(&self) -> &Session {
        &self.session
    }
    pub(crate) fn cancel(&self) -> &tokio_util::sync::CancellationToken {
        &self.cancel
    }
}

#[async_trait]
impl Command for EditCommand {
    type Frontend = Box<dyn EditCommandFrontend>;
    type Outcome = EditOutcome;

    async fn run_with_frontend(
        self,
        mut frontend: Self::Frontend,
    ) -> Result<Self::Outcome, CommandError> {
        let kind = match &self.sub {
            EditSubcommand::Spec(_) => EditKind::Spec,
            EditSubcommand::Workflow(_) => EditKind::Workflow,
            EditSubcommand::Skill(_) => EditKind::Skill,
            EditSubcommand::Agent(_) => EditKind::Agent,
        };
        // Before any lookup or question: an edit runs only where its agent can.
        crate::command::project::authoring::require_authoring_runtime(
            &self.engines,
            kind.label(),
            frontend.as_mut(),
        )?;
        let outcome = match self.sub.clone() {
            EditSubcommand::Spec(flags) => spec::run(&self, flags, frontend.as_mut()).await?,
            EditSubcommand::Workflow(flags) => {
                workflow::run(&self, flags, frontend.as_mut()).await?
            }
            EditSubcommand::Skill(flags) => skill::run(&self, flags, frontend.as_mut()).await?,
            EditSubcommand::Agent(flags) => agent::run(&self, flags, frontend.as_mut()).await?,
        };
        frontend.show_edit_outcome(&outcome);
        frontend.replay_queued();
        Ok(outcome)
    }
}

/// Every edit session mounts the whole repository (`session.git_root()`):
/// the target mapping depends on it. Ask for mount-scope consent like other
/// launches and refuse, rather than silently widen, a current-directory-only
/// choice. `prepare_authoring` asks it for every `edit` and `new` launch,
/// after the agent-independent refusals and before any question, seed,
/// stage or draft.
///
/// A named project has no such choice: each binding's approved mount scope
/// and the admitted launch plan decide every mount (WI 0118).
pub(crate) fn require_repository_mount(
    session: &Session,
    frontend: &mut dyn LaunchReportFrontend,
    label: &str,
) -> Result<(), CommandError> {
    if session.project_membership().is_some() {
        return Ok(());
    }
    let mount = crate::command::commands::mount_scope::MountScope::resolve(
        session.working_dir(),
        session.git_root(),
        frontend,
    )?;
    if mount.current_dir_only().is_some() {
        let error = EditError::RepositoryMountRequired {
            command: label.to_string(),
            git_root: session.git_root().to_path_buf(),
        };
        // The message starts with the command, so it carries no prefix.
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: error.to_string(),
        });
        return Err(error.into());
    }
    Ok(())
}

pub(crate) fn run_options(flags: &EditCommonFlags) -> AgentRunOptions {
    AgentRunOptions {
        // The effective yolo/auto come from the policy step
        // (`PreparedAuthoring::apply`).
        yolo_authorized: flags.yolo.explicit,
        allow_docker: flags.allow_docker,
        non_interactive: flags.headless,
        model: flags.model.clone(),
        agent_flags: flags.agent_flags.clone(),
        ..AgentRunOptions::default()
    }
}

mod agent;
pub(crate) mod artifact;
mod skill;
mod spec;
mod workflow;
