//! Catalogue input adapter and flags for `exec prompt`.

use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;

#[derive(Debug, Clone, Default)]
pub struct ExecPromptCommandFlags {
    pub prompt: Option<String>,
    /// Raw `--work-item` reference, resolved at run time (WI 0147).
    pub work_item: Option<String>,
    /// The prompted-session flags shared with `chat`.
    pub session: crate::command::launch::SessionLaunchFlags,
}

impl super::ExecPromptCommand {
    /// Construct from the catalogue-resolved input (WI 0113 F-10). A
    /// whitespace-only positional prompt is normalised to `None`; the
    /// prompt-or-work-item requirement is checked at run time.
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        crate::command::project::admission::require_direct_job_admission(ctx)?;
        // Only `--prerequisite-identity` exists on a prompt. An API client may only
        // narrow what the server grants, exactly as for `exec workflow`.
        use crate::command::commands::workflow_prerequisites as prerequisites_flow;
        let mut prerequisites = prerequisites_flow::parse_identity_only(ctx)?;
        let ceiling = prerequisites_flow::remote_ceiling(&ctx.session);
        prerequisites_flow::check_flag_widening(ctx.caller.frontend(), &prerequisites, &ceiling)?;
        prerequisites_flow::apply_identity_ceiling(
            ctx.caller.frontend(),
            &mut prerequisites,
            &ceiling,
        );
        let prompt = match ctx.args.get("prompt") {
            Some(prompt) if prompt.trim().is_empty() => None,
            other => other.map(str::to_string),
        };
        if ctx.session.inline_work_item().is_none() {
            require_task(prompt.as_deref(), ctx.flags.str("work-item"), &ctx.path())?;
        }
        Ok(Self::new(
            ExecPromptCommandFlags {
                prompt,
                work_item: ctx.flags.string("work-item"),
                session: crate::command::launch::SessionLaunchFlags::from_context(ctx)?,
            },
            ctx.engines.clone(),
            ctx.session.clone(),
        )
        .with_cancellation(ctx.cancel.clone())
        .with_output_dir(ctx.output_dir.clone())
        .with_profile(crate::command::commands::launch_policy::settings_profile::ProfileRequest::from_context(ctx)?)
        .with_workspace_access(crate::data::workspace::WorkspaceAccess::from_read_only(
            ctx.flags
                .bool(crate::data::workspace::READ_ONLY_WORKSPACE_FLAG),
        ))
        .with_prerequisites(prerequisites))
    }
}

/// Task presence is independent of interaction mode and provider selection.
pub(super) fn require_task(
    prompt: Option<&str>,
    work_item: Option<&str>,
    path: &[&str],
) -> Result<(), CommandError> {
    if prompt.is_some_and(|p| !p.trim().is_empty())
        || work_item.is_some_and(|p| !p.trim().is_empty())
    {
        return Ok(());
    }
    Err(missing_task(path))
}

/// The refusal of an `exec prompt` with no nonblank task.
pub(super) fn missing_task(path: &[&str]) -> CommandError {
    CommandError::InvalidArgumentValue {
        command: path.iter().map(|s| (*s).to_string()).collect(),
        argument: "prompt".into(),
        reason: "exec prompt requires a nonblank task or --work-item; use `awman chat --automation` for an idle terminal where available.".into(),
    }
}
