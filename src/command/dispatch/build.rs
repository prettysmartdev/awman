//! The catalogue's command constructors.
//!
//! [`CommandSpec::build`](crate::command::dispatch::catalogue::CommandSpec)
//! holds one of these function pointers, which is the whole of
//! `Dispatch::build_command`'s per-command knowledge after WI 0113 F-10: look
//! the spec up, hand its `build` a [`BuildContext`], and return what it
//! constructs. Each function is a one-line adaptor over the command's own
//! `from_input` constructor, so the construction logic itself lives with the
//! command in `src/command/commands/`, never here.
//!
//! A command with several subcommands (`agents`, `config`, `daemon`, `squad`, `new`, `edit`,
//! `remote`) registers the *same* function on every leaf: its
//! `from_input` selects the subcommand from
//! [`CallerContext::leaf`](crate::command::dispatch::CallerContext::leaf).

use crate::command::commands::agents::AgentsCommand;
use crate::command::commands::attach::AttachCommand;
use crate::command::commands::chat::ChatCommand;
use crate::command::commands::clean::CleanCommand;
use crate::command::commands::config::ConfigCommand;
use crate::command::commands::edit::EditCommand;
use crate::command::commands::exec_prompt::ExecPromptCommand;
use crate::command::commands::exec_workflow::ExecWorkflowCommand;
use crate::command::commands::init::InitCommand;
use crate::command::commands::new::NewCommand;
use crate::command::commands::ready::ReadyCommand;
use crate::command::commands::remote::RemoteCommand;
use crate::command::commands::squad::commands::SquadCommand;
use crate::command::dispatch::{BuildContext, BuiltCommand};
use crate::command::error::CommandError;

pub fn queue(ctx: &BuildContext<'_>) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Queue(
        crate::command::worker::pick::QueueCommand::from_input(ctx)?,
    ))
}
pub fn queue_pick(ctx: &BuildContext<'_>) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::QueuePick(
        crate::command::worker::pick::QueuePickCommand::from_input(ctx)?,
    ))
}

/// The signature every `CommandSpec::build` holds.
pub type CommandBuilder = fn(&BuildContext) -> Result<BuiltCommand, CommandError>;

/// The builder for a spec that is not itself runnable: the catalogue root, a
/// grouping parent such as `exec` or `config`.
///
/// `projections::parity_test::every_runnable_command_builds_and_every_grouping_spec_refuses`
/// pins which specs may legitimately use it, so a new leaf cannot quietly
/// arrive without a constructor — the omission that hid `squad attach` from
/// `Dispatch` (WI 0113 F-01).
pub fn unsupported(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Err(CommandError::unknown_command(&ctx.path()))
}

/// `view` (WI 0142): a frontend entry point, never run through `Dispatch`.
/// The binary hands its flags to the TUI (`ViewCommand::run` with the TUI's
/// `ViewEntry`); a command box or relay that names it is refused here after
/// its flags are validated.
pub fn view(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    crate::command::commands::view::ViewArgs::from_input(ctx)?;
    Err(CommandError::Other(
        crate::command::commands::view::NOT_DISPATCHED.into(),
    ))
}

pub fn init(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Init(InitCommand::from_input(ctx)?))
}

pub fn project_setup(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::ProjectSetup(
        crate::command::project::setup::ProjectSetupCommand::from_context(ctx)?,
    ))
}

/// `project create|list|show|edit|approve|delete` (WI 0118): one constructor
/// for every leaf, which selects the action from the canonical path.
pub fn project_manage(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::ProjectManage(
        crate::command::project::management::ProjectManageCommand::from_context(ctx)?,
    ))
}

pub fn ready(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    ReadyCommand::build_from_input(ctx)
}

pub fn chat(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Chat(ChatCommand::from_input(ctx)?))
}

pub fn attach(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Attach(AttachCommand::from_input(ctx)?))
}

pub fn agents(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Agents(AgentsCommand::from_input(ctx)?))
}

pub fn config(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Config(ConfigCommand::from_input(ctx)?))
}

pub fn worker_link(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::WorkerLink(
        crate::command::commands::worker::WorkerLinkCommand::from_input(ctx)?,
    ))
}

pub fn exec_prompt(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::ExecPrompt(ExecPromptCommand::from_input(
        ctx,
    )?))
}

pub fn exec_workflow(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::ExecWorkflow(ExecWorkflowCommand::from_input(
        ctx,
    )?))
}

pub fn daemon(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Daemon(
        crate::command::commands::daemon::lifecycle::DaemonCommand::from_input(ctx)?,
    ))
}

pub fn squad(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Squad(SquadCommand::from_input(ctx)?))
}

pub fn squad_attach(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Attach(AttachCommand::from_task_input(
        ctx,
        &ctx.args.require("name")?,
    )?))
}

pub fn remote(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Remote(RemoteCommand::from_input(ctx)?))
}

pub fn new(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::New(NewCommand::from_input(ctx)?))
}

pub fn edit(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Edit(EditCommand::from_input(ctx)?))
}

pub fn clean(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Clean(CleanCommand::from_input(ctx)?))
}

pub fn daemon_api(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::DaemonApi(
        crate::command::commands::daemon::api::DaemonApiCommand::from_input(ctx)?,
    ))
}

pub fn link(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Link(
        crate::command::commands::link::LinkCommand::from_input(ctx)?,
    ))
}

/// The builder for a leaf the catalogue declares before its Layer 2 command
/// exists (WI 0070, `catalogue::PENDING_OPTIONS`). Its flags and arguments
/// have already been parsed and validated; the command is then refused as
/// invalid usage instead of being reported as unknown. The step that
/// implements the command replaces this with its real builder and deletes
/// the pending row.
pub fn pending(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Err(CommandError::option_pending(&ctx.path(), None))
}

pub fn agents_profile(ctx: &BuildContext) -> Result<BuiltCommand, CommandError> {
    Ok(BuiltCommand::Agents(AgentsCommand::Profile(Box::new(
        crate::command::commands::agents::profile::ProfileCommand::from_input(ctx)?,
    ))))
}
