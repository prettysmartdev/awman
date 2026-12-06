//! The launch flags `chat` and `exec prompt` share, parsed once and turned
//! into a [`SessionLaunch`] once.

use super::SessionLaunch;
use crate::command::commands::launch_policy::settings_profile::ProfileRequest;
use crate::command::commands::launch_policy::ModeRequest;
use crate::command::dispatch::catalogue::SessionWorktreeTarget;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::command::worker::project::AdmittedProjectJob;
use crate::data::config::LaunchMode;
use crate::data::workspace::WorkspaceAccess;

/// The prompted-session flags common to `chat` and `exec prompt`.
#[derive(Debug, Clone, Default)]
pub struct SessionLaunchFlags {
    pub non_interactive: bool,
    pub plan: bool,
    pub allow_docker: bool,
    pub yolo: bool,
    pub yolo_authorized: bool,
    pub auto: bool,
    /// `--auto` was supplied by the caller, not a frontend default.
    pub auto_explicit: bool,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub launch_mode: Option<LaunchMode>,
    pub overlay: Vec<String>,
    /// `--agent-flag` values; `None` lets config `agentFlags` apply.
    pub agent_flags: Option<Vec<String>>,
    pub session_worktree: Option<SessionWorktreeTarget>,
    /// `--automation[=auto|require_full]` (WI 0070); `None` when omitted.
    pub automation: Option<crate::data::automation::AutomationMode>,
}

impl SessionLaunchFlags {
    /// Read the shared flags from the catalogue-resolved input.
    pub fn from_context(ctx: &BuildContext) -> Result<Self, CommandError> {
        Ok(Self {
            non_interactive: ctx.flags.bool("headless"),
            plan: ctx.flags.bool("plan"),
            allow_docker: ctx.flags.bool("allow-docker"),
            yolo: ctx.flags.bool("yolo"),
            yolo_authorized: ctx.flags.explicit("yolo"),
            auto: ctx.flags.bool("auto"),
            auto_explicit: ctx.flags.explicit("auto"),
            agent: ctx.flags.string("agent"),
            model: ctx.flags.string("model"),
            launch_mode: None, // `--set agents.launchMode=…` (WI 0139)
            overlay: ctx.flags.strs("overlay").to_vec(),
            agent_flags: crate::command::dispatch::parse_agent_flags(
                ctx.flags.strs("agent-flag"),
                &ctx.path(),
            )?,
            session_worktree: ctx
                .flags
                .string("branch")
                .map(SessionWorktreeTarget::Branch)
                .or_else(|| {
                    ctx.flags
                        .string("pr")
                        .map(SessionWorktreeTarget::PullRequest)
                })
                .or_else(|| {
                    ctx.flags
                        .string("worktree")
                        .map(SessionWorktreeTarget::Existing)
                }),
            automation: ctx
                .flags
                .r#enum(crate::data::automation::AUTOMATION_FLAG)
                .and_then(crate::data::automation::AutomationMode::parse),
        })
    }
}

impl SessionLaunch {
    /// A launch without a task, output directory or prerequisites; `exec
    /// prompt` sets those on the result.
    pub fn from_flags(
        command: &'static [&'static str],
        flags: SessionLaunchFlags,
        profile: ProfileRequest,
        workspace_access: WorkspaceAccess,
        admitted_project: Option<Box<AdmittedProjectJob>>,
    ) -> Self {
        Self {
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
            workspace_access,
            allow_docker: flags.allow_docker,
            non_interactive: flags.non_interactive,
            automation: flags.automation,
            overlays: flags.overlay,
            worktree: flags.session_worktree,
            profile,
            task: None,
            output_dir: None,
            prerequisites: Default::default(),
            admitted_project: admitted_project.map(std::sync::Arc::from),
        }
    }
}
