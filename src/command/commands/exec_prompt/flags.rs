//! Catalogue input adapter and flags for `exec prompt`.

use crate::command::dispatch::BuildContext;
use crate::command::error::CommandError;

#[derive(Debug, Clone, Default)]
pub struct ExecPromptCommandFlags {
    /// The positional prompt; `None` when blank.
    pub prompt: Option<String>,
    /// Raw `--work-item` reference, resolved at run time (WI 0147); `None`
    /// when blank.
    pub work_item: Option<String>,
    /// The host directory mounted read-write at `/awman/output` (WI 0137
    /// §3). Set only under the API; emptied at the start of every run, since
    /// a restarted `exec prompt` reruns from scratch.
    pub output_dir: Option<std::path::PathBuf>,
    /// `--prerequisite-identity` (the only prerequisite a prompt takes).
    pub prerequisites: crate::data::config::flags::PrerequisiteFlags,
    /// The prompted-session flags shared with `chat`.
    pub session: crate::command::launch::SessionLaunchFlags,
}

impl super::ExecPromptCommand {
    /// Construct from the catalogue-resolved input (WI 0113 F-10). A blank
    /// prompt or `--work-item` is normalised to `None`; one of them (or a
    /// session's inline work item) is required.
    pub fn from_input(ctx: &BuildContext) -> Result<Self, CommandError> {
        let session = crate::command::launch::SessionLaunchFlags::from_context(ctx)?;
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
        let nonblank = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
        let prompt = nonblank(ctx.args.get("prompt").map(str::to_string));
        let work_item = nonblank(ctx.flags.string("work-item"));
        if prompt.is_none() && work_item.is_none() && ctx.session.inline_work_item().is_none() {
            return Err(missing_task(&ctx.path()));
        }
        Ok(Self::new(
            ExecPromptCommandFlags {
                prompt,
                work_item,
                output_dir: ctx.output_dir.clone(),
                prerequisites,
                session,
            },
            ctx.engines.clone(),
            ctx.session.clone(),
        ))
    }
}

/// The refusal of an `exec prompt` with no nonblank task.
pub(super) fn missing_task(path: &[&str]) -> CommandError {
    CommandError::InvalidArgumentValue {
        command: path.iter().map(|s| (*s).to_string()).collect(),
        argument: "prompt".into(),
        reason: "exec prompt requires a nonblank task or --work-item; use `awman chat --automation` for an idle terminal where available.".into(),
    }
}
