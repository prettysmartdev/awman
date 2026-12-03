//! Read-only input selection, before any workflow allocation or preparation.
use super::WorkflowPrerequisiteFrontend;
use crate::command::error::CommandError;
use crate::data::message::{MessageLevel, UserMessage};
use crate::data::prompt::{Choice, Prompt};
use crate::data::session::Session;
use std::path::{Component, Path, PathBuf};

/// Resolve a workflow name without letting a same-named checkout file silently
/// shadow the selected setup source. Explicit paths never trigger a search.
pub fn resolve_workflow_file(
    session: &Session,
    argument: &Path,
    check_only: bool,
    frontend: &mut dyn WorkflowPrerequisiteFrontend,
) -> Result<PathBuf, CommandError> {
    let explicit = argument.is_absolute()
        || matches!(
            argument.components().next(),
            Some(Component::CurDir | Component::ParentDir)
        );
    let mut searched = vec![session.working_dir().join(argument)];
    if !explicit {
        if let Some(project) = session.project() {
            searched.push(project.setup_root.path().join(argument));
            if argument.components().count() == 1 {
                searched.push(project.setup_root.workflows_dir().join(argument));
            }
        }
    }
    let mut found = Vec::new();
    for path in &searched {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {
                let path = path.canonicalize().map_err(|e| {
                    CommandError::Other(format!(
                        "cannot resolve workflow file {}: {e}; check its permissions", path.display()
                    ))
                })?;
                if !found.contains(&path) {
                    found.push(path);
                }
            }
            Ok(_) => {
                return Err(CommandError::Other(format!(
                    "workflow path {} is not a regular file; pass a workflow .toml or .yaml file", path.display()
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(CommandError::Other(format!(
                    "cannot inspect workflow file {}: {e}; check its permissions or pass an absolute path", path.display()
                )))
            }
        }
    }
    if found.is_empty() {
        let locations = searched
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        frontend.write_message(UserMessage {
            level: MessageLevel::Error,
            text: format!("Workflow file not found. Checked:\n{locations}\nPass an existing absolute path, or create the workflow in the selected setup's .awman/workflows directory."),
        });
        return Err(CommandError::WorkflowFileNotFound {
            path: searched.remove(0),
        });
    }
    let selected = if found.len() == 1 {
        0
    } else {
        let details = found
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        let error = CommandError::AmbiguousWorkflowFile {
            choices: details.clone(),
        };
        if check_only || !frontend.can_ask_prerequisites() {
            frontend.write_message(UserMessage {
                level: MessageLevel::Error,
                text: error.to_string(),
            });
            return Err(error);
        }
        let labels = found
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>();
        select_prerequisite(
            "Choose the workflow file",
            &error.to_string(),
            &labels,
            frontend,
        )?
    };
    let selected = found.remove(selected);
    frontend.write_message(UserMessage {
        level: MessageLevel::Info,
        text: format!("Workflow file: {}", selected.display()),
    });
    Ok(selected)
}

/// Page large choice lists through the same prerequisite frontend as short
/// lists. Dismissal always aborts; navigation is never an implicit selection.
pub fn select_prerequisite(
    title: &str,
    body: &str,
    labels: &[String],
    frontend: &mut dyn WorkflowPrerequisiteFrontend,
) -> Result<usize, CommandError> {
    const PAGE: usize = 7;
    const NEXT: usize = usize::MAX;
    const PREVIOUS: usize = usize::MAX - 1;
    if labels.is_empty() {
        return Err(CommandError::Other(
            "no verified choices are available; supply an explicit workflow or work item reference"
                .into(),
        ));
    }
    let mut start = 0;
    loop {
        let end = (start + PAGE).min(labels.len());
        let choices = labels[start..end]
            .iter()
            .enumerate()
            .map(|(i, label)| Choice::new(char::from(b'1' + i as u8), label.clone(), start + i))
            .collect();
        let mut page = Prompt::new(title, body, choices, None);
        if start > 0 {
            page.choices
                .push(Choice::new('p', "Previous choices", PREVIOUS));
        }
        if end < labels.len() {
            page.choices.push(Choice::new('n', "More choices", NEXT));
        }
        if labels.len() > PAGE {
            page.title = format!("{} ({}–{} of {})", title, start + 1, end, labels.len());
        }
        let answer = frontend.ask_prerequisite_work_item(&page)?;
        match answer {
            NEXT if end < labels.len() => start = end,
            PREVIOUS if start > 0 => start -= PAGE,
            value if (start..end).contains(&value) => return Ok(value),
            _ => return Err(CommandError::Aborted),
        }
    }
}
