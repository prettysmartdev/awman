//! Create a workflow seed, then let an agent author it through the shared artifact session.
use super::*;

pub(super) async fn run(
    command: &NewCommand,
    f: NewWorkflowFlags,
    frontend: &mut dyn NewCommandFrontend,
) -> Result<NewOutcome, CommandError> {
    const LABEL: &str = "new workflow";
    command.engines.require_container_runtime()?;
    let title = f
        .input
        .title(f.non_interactive, || frontend.ask_workflow_title())?;
    let summary = f
        .input
        .summary(f.non_interactive, || frontend.ask_workflow_summary())?;
    let name = crate::command::work_item::spec_service::slugify(&title);
    // Project-owned setup keeps its workflows in the project folder's
    // `.awman/workflows`; nothing is written to a bound repository.
    let setup = crate::command::project::authoring::authoring_setup_root(&command.session);
    let dirs = WorkflowDirs::from_setup_root(command.session.env(), &setup)?;
    let dir = if f.global {
        dirs.global_dir()
    } else if setup.is_project_owned() {
        setup.workflows_dir()
    } else {
        setup
            .path()
            .join(crate::data::fs::edit_target::REPO_ASPEC_WORKFLOWS_DIR)
    };
    let path = dir.join(format!("{name}.{}", f.format));
    // Serialization quotes user text; no title can inject workflow fields.
    let seed = match f.format.as_str() {
        "toml" => format!("title = {}\n", toml::Value::String(title)),
        "yaml" => serde_yaml::to_string(&serde_json::json!({"title": title, "steps": []}))
            .map_err(|e| CommandError::Other(e.to_string()))?,
        other => {
            return Err(CommandError::Other(format!(
                "unsupported workflow format: {other}"
            )))
        }
    };
    let root = if f.global {
        crate::data::fs::data_paths::data_home(command.session.env())?.into()
    } else {
        setup.path().to_path_buf()
    };
    // Admit the launch before the seed exists (WI 0118).
    let prepared = prepare_new(
        command,
        LABEL,
        crate::command::project::authoring::AuthoringModes::yolo_only(
            f.yolo,
            f.yolo_authorized,
            f.non_interactive,
        ),
        frontend,
    )
    .await?;
    require_destination(&prepared, f.global, &path, LABEL, frontend)?;
    let created_dirs = missing_dirs(&dir);
    write_seed(&root, &path, &seed)?;
    author_artifact(
        command,
        crate::data::fs::edit_target::ArtifactKind::Workflow,
        &path,
        f.global,
        NewSession {
            headless: f.non_interactive,
            yolo: f.yolo,
            yolo_authorized: f.yolo_authorized,
            summary,
        },
        prepared,
        CreatedSeed {
            files: vec![(path.clone(), seed.into_bytes())],
            dirs: created_dirs,
        },
        frontend,
    )
    .await?;
    Ok(NewOutcome::Workflow(NewWorkflowOutcome {
        global: f.global,
        format: f.format,
        path: Some(path.display().to_string()),
    }))
}
