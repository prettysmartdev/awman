//! Project facts sealed in ordinary workflow state as well as cleanup state.
use super::*;
use crate::data::workflow_state::{ProjectWorkflowRepoScope, ProjectWorkflowRun};
use std::collections::BTreeMap;

pub(super) fn project_run_identity(
    plan: &crate::data::project::ResolvedProjectWorkspace,
    contexts: &crate::data::context::RepoContextIdentities,
    prerequisites: &PreparedPrerequisites,
    engines: &Engines,
    image_root: &Path,
    phase_image: String,
    workflow: &Workflow,
) -> Result<ProjectWorkflowRun, CommandError> {
    let mut tags: Vec<_> = prerequisites
        .report
        .checks
        .iter()
        .filter_map(|check| match &check.prerequisite {
            crate::data::workflow_prerequisites::WorkflowPrerequisite::AgentImage {
                tag, ..
            } => Some(tag.clone()),
            _ => None,
        })
        .collect();
    tags.push(phase_image);
    snapshot(plan, contexts, engines, image_root, &tags, workflow)
}

pub(super) fn snapshot(
    plan: &crate::data::project::ResolvedProjectWorkspace,
    contexts: &crate::data::context::RepoContextIdentities,
    engines: &Engines,
    image_root: &Path,
    tags: &[String],
    workflow: &Workflow,
) -> Result<ProjectWorkflowRun, CommandError> {
    let mut repository_scopes = BTreeMap::new();
    let entries = workflow
        .setup
        .iter()
        .enumerate()
        .map(|(i, e)| (format!("setup:{i}"), e.repo.as_deref(), e.repos.as_deref()))
        .chain(workflow.steps.iter().map(|e| {
            (
                format!("step:{}", e.name),
                e.repo.as_deref(),
                e.repos.as_deref(),
            )
        }))
        .chain(workflow.teardown.iter().enumerate().map(|(i, e)| {
            (
                format!("teardown:{i}"),
                e.repo.as_deref(),
                e.repos.as_deref(),
            )
        }));
    for (entry, repo, repos) in entries {
        let (view, _) = plan
            .step_view(repo, repos, plan.access())
            .map_err(crate::engine::error::EngineError::from)?;
        let cwd = plan
            .pin()
            .bindings
            .iter()
            .find(|b| repo.map_or(b.id == plan.pin().primary, |slug| b.slug.as_str() == slug))
            .ok_or_else(|| CommandError::Other("entry working repository is unavailable".into()))?
            .id;
        repository_scopes.insert(
            entry,
            ProjectWorkflowRepoScope {
                cwd,
                mounted: view.repos().iter().map(|r| r.binding).collect(),
            },
        );
    }
    let mut images = BTreeMap::new();
    for tag in tags {
        let metadata = engines.runtime.inspect_image(tag)?.ok_or_else(|| {
            CommandError::Other(format!("cannot seal project image {tag}: image is missing"))
        })?;
        plan.pin_image(tag, &metadata.id)
            .map_err(crate::engine::error::EngineError::from)?;
        images.insert(tag.clone(), metadata.id);
    }
    let mut setup_files = BTreeMap::new();
    for relative in ["Dockerfile.dev", ".dockerignore", "AGENTS.md"] {
        fingerprint_file(image_root, Path::new(relative), &mut setup_files)?;
    }
    fingerprint_setup_dir(image_root, Path::new(".awman"), &mut setup_files, 0)?;
    Ok(ProjectWorkflowRun {
        plan: plan.to_persisted(),
        repository_scopes,
        contexts: contexts.to_map(),
        images,
        setup_files,
    })
}

fn fingerprint_file(
    root: &Path,
    relative: &Path,
    hashes: &mut BTreeMap<String, String>,
) -> Result<(), CommandError> {
    let path = root.join(relative);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(CommandError::Other(format!(
                "reading project setup {}: {e}",
                path.display()
            )))
        }
        Ok(_) => {}
    }
    // Root-anchored no-follow reads also allow binary setup resources. Only
    // digests enter state; setup bodies can contain private configuration.
    use std::io::Read;
    let key = relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let file = crate::data::image_inputs::DirBuildContext::new(root)
        .open_file(&key)
        .map_err(|e| {
            CommandError::Other(format!("reading project setup {}: {e}", path.display()))
        })?;
    let mut content = Vec::new();
    file.take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut content)
        .map_err(|e| CommandError::Other(format!("reading project setup: {e}")))?;
    if content.len() > 2 * 1024 * 1024 {
        return Err(CommandError::Other(format!(
            "project setup file is too large: {}",
            path.display()
        )));
    }
    hashes.insert(
        relative.to_string_lossy().into_owned(),
        crate::data::fs::hash::sha256_hex(&content),
    );
    Ok(())
}

fn fingerprint_setup_dir(
    root: &Path,
    relative: &Path,
    hashes: &mut BTreeMap<String, String>,
    depth: usize,
) -> Result<(), CommandError> {
    let path = root.join(relative);
    let meta = match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(CommandError::Other(e.to_string())),
        Ok(meta) => meta,
    };
    if !meta.is_dir() || meta.file_type().is_symlink() || depth > 16 {
        return Err(CommandError::Other(format!(
            "unsafe project setup directory: {}",
            path.display()
        )));
    }
    for entry in std::fs::read_dir(&path)
        .map_err(|e| CommandError::Other(format!("reading project setup: {e}")))?
    {
        let entry =
            entry.map_err(|e| CommandError::Other(format!("reading project setup: {e}")))?;
        if hashes.len() >= 4096 {
            return Err(CommandError::Other(
                "project setup exceeds the resume fingerprint limit".into(),
            ));
        }
        let relative = relative.join(entry.file_name());
        if entry
            .file_type()
            .map_err(|e| CommandError::Other(e.to_string()))?
            .is_dir()
        {
            fingerprint_setup_dir(root, &relative, hashes, depth + 1)?;
        } else {
            fingerprint_file(root, &relative, hashes)?;
        }
    }
    Ok(())
}
