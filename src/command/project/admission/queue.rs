//! Worker execution adapter for the deliberately small admitted prompt intent.
use super::*;
use crate::command::{
    commands::exec_prompt::{ExecPromptCommand, ExecPromptCommandFlags},
    dispatch::{BuiltCommand, CommandOutcome, Dispatch, DispatchFrontend},
};

pub enum QueuedDispatch<F: DispatchFrontend> {
    Ordinary(Box<Dispatch<F>>),
    Project(Box<Result<BuiltCommand, CommandError>>, F),
}
impl<F: DispatchFrontend> QueuedDispatch<F> {
    pub async fn run_command(self, parts: &[&str]) -> Result<CommandOutcome, CommandError> {
        match self {
            Self::Ordinary(dispatch) => dispatch.run_command(parts).await,
            Self::Project(command, frontend) => (*command)?.run_with_frontend(frontend).await,
        }
    }
}

pub fn build(
    mut admitted: AdmittedProjectJob,
    command: &CommandRecord,
    engines: Engines,
    cancel: tokio_util::sync::CancellationToken,
    output: std::path::PathBuf,
    frontend: crate::command::dispatch::catalogue::FrontendKind,
) -> Result<BuiltCommand, CommandError> {
    let args: Vec<String> =
        serde_json::from_str(&command.args).map_err(|_| refusal(AdmissionRefusal::JobMismatch))?;
    if command.subcommand != "exec prompt"
        || args.len() != 2
        || args[0] != "--"
        || args[1].trim().is_empty()
    {
        return Err(refusal(AdmissionRefusal::Unsupported));
    }
    let agent = admitted.primary_agent.as_str().to_owned();
    let access = admitted.snapshot.plan().access();
    admitted.output_dir = Some(output.clone());
    let flags = ExecPromptCommandFlags {
        prompt: Some(args[1].clone()),
        work_item: None,
        session: crate::command::launch::SessionLaunchFlags {
            non_interactive: true,
            plan: false,
            allow_docker: false,
            // The frontend's default, as ordinary dispatch applies it. A default
            // never authorizes a strict-mode agent.
            yolo: crate::command::dispatch::projections::raw_args::frontend_bool_default(
                frontend, "yolo",
            ),
            yolo_authorized: false,
            auto: false,
            auto_explicit: false,
            agent: Some(agent),
            model: None,
            launch_mode: Some(LaunchMode::Stdio),
            overlay: Vec::new(),
            agent_flags: None,
            session_worktree: None,
            automation: None,
        },
    };
    Ok(BuiltCommand::ExecPrompt(
        ExecPromptCommand::new(flags, engines, admitted.session.clone())
            .with_workspace_access(access)
            .with_cancellation(cancel)
            .with_output_dir(Some(output))
            .with_admitted_project(admitted),
    ))
}
