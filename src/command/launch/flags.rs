//! The launch flags `chat` and `exec prompt` share, parsed once. A
//! [`SessionLaunch`](super::SessionLaunch) carries them as they are.

use tokio_util::sync::CancellationToken;

use crate::command::commands::launch_policy::settings_profile::ProfileRequest;
use crate::command::commands::launch_policy::ModeRequest;
use crate::command::dispatch::catalogue::SessionWorktreeTarget;
use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;
use crate::data::config::LaunchMode;
use crate::data::workspace::WorkspaceAccess;

/// The prompted-session flags common to `chat` and `exec prompt`.
#[derive(Debug, Clone, Default)]
pub struct SessionLaunchFlags {
    pub non_interactive: bool,
    pub plan: bool,
    pub allow_docker: bool,
    pub yolo: ModeRequest,
    pub auto: ModeRequest,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub launch_mode: Option<LaunchMode>,
    pub overlay: Vec<String>,
    /// `--agent-flag` values; `None` lets config `agents.flags` apply.
    pub agent_flags: Option<Vec<String>>,
    pub session_worktree: Option<SessionWorktreeTarget>,
    /// `--automation[=auto|require_full]` (WI 0070); `None` when omitted.
    pub automation: Option<crate::data::automation::AutomationMode>,
    /// `--settings-profile` and `--agent-session`.
    pub profile: ProfileRequest,
    /// `--read-only-workspace`; a read-only lease engine adds to it.
    pub workspace_access: WorkspaceAccess,
    /// The command's cancellation (daemon or API cancel, foreground
    /// interrupt): once fired the agent is stopped and the launch ends.
    pub cancel: CancellationToken,
}

impl SessionWorktreeTarget {
    pub(crate) fn from_context(ctx: &BuildContext) -> Option<Self> {
        let value = |flag| ctx.flags.string(flag);
        value("branch")
            .map(Self::Branch)
            .or_else(|| value("pr").map(Self::PullRequest))
            .or_else(|| value("worktree").map(Self::Existing))
    }

    /// The flag this target was given with.
    pub(crate) fn flag(&self) -> &'static str {
        match self {
            Self::Branch(_) => "branch",
            Self::PullRequest(_) => "pr",
            Self::Existing(_) => "worktree",
        }
    }
}

impl SessionLaunchFlags {
    /// Read the shared flags from the catalogue-resolved input. A named
    /// project's job is only ever run from the queue, never directly.
    pub fn from_context(ctx: &BuildContext) -> Result<Self, CommandError> {
        crate::command::project::admission::require_direct_job_admission(ctx)?;
        Ok(Self {
            non_interactive: ctx.flags.bool("headless"),
            plan: ctx.flags.bool("plan"),
            allow_docker: crate::command::commands::launch_policy::effective_docker_grant(
                &ctx.session,
                ctx.flags.strs("overlay"),
            )?,
            yolo: ModeRequest::from_flags(ctx, "yolo"),
            auto: ModeRequest::from_flags(ctx, "auto"),
            agent: ctx.flags.string("agent"),
            model: ctx.flags.string("model"),
            launch_mode: None, // `--set agents.launchMode=…` (WI 0139)
            overlay: ctx.flags.strs("overlay").to_vec(),
            agent_flags: crate::command::dispatch::parse_agent_flags(
                ctx.flags.strs("agent-flag"),
                &ctx.path(),
            )?,
            session_worktree: SessionWorktreeTarget::from_context(ctx),
            automation: ctx
                .flags
                .r#enum(crate::data::automation::AUTOMATION_FLAG)
                .and_then(crate::data::automation::AutomationMode::parse),
            profile: ProfileRequest::from_context(ctx)?,
            workspace_access: WorkspaceAccess::from_read_only(
                ctx.flags
                    .bool(crate::data::workspace::READ_ONLY_WORKSPACE_FLAG),
            ),
            cancel: ctx.cancel.clone(),
        })
    }
}
