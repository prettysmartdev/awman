//! Command-driven conversation for the sectioned squad task editor.
use std::path::Path;

use super::commands::{
    ask_task_prerequisites, resolved_git_root, warn_unmet_env, workspace_is_parent_of,
    SquadCommandFrontend, SquadOutcome, TaskChange,
};
use super::definition::issue;
use super::gateway::TaskGateway;
use super::task_policy::{reviewed_task_policy, TaskPrerequisitePlan};
use crate::command::{dispatch::Engines, error::CommandError};
use crate::data::{
    config::env::EnvSnapshot, fs::task_store::TaskWorkspace, project::ProjectLaunchRef,
    squad_task_editor::*,
};
use crate::engine::git::GitEngine;

pub(crate) fn required_workspace_approvals(
    create: &TaskCreateDraft,
    git_engine: &GitEngine,
    cwd: Option<&Path>,
    local_user: bool,
) -> Vec<RequiredApproval> {
    let TaskWorkspace::Custom(path) = &create.workspace else {
        return Vec::new();
    };
    let requested = if path.is_relative() {
        cwd.map_or_else(|| path.clone(), |cwd| cwd.join(path))
    } else {
        path.clone()
    };
    let Ok(canonical) = std::fs::canonicalize(&requested) else {
        return Vec::new();
    };
    let mut required = Vec::new();
    let mut add = |kind, prompt: crate::data::prompt::Prompt<bool>| {
        if !create
            .approvals
            .iter()
            .any(|approval| approval.kind == kind && approval.path == canonical)
        {
            required.push(RequiredApproval {
                kind,
                path: canonical.clone(),
                title: prompt.title,
                body: prompt.body,
            });
        }
    };
    if local_user {
        if let Some(cwd) = cwd.filter(|cwd| workspace_is_parent_of(&canonical, cwd)) {
            add(
                WorkspaceApprovalKind::ParentDirectory,
                crate::command::prompts::squad_parent_directory_workspace(&canonical, cwd),
            );
        }
    }
    if resolved_git_root(git_engine, &canonical).as_ref() != Some(&canonical) {
        add(
            WorkspaceApprovalKind::NonGitRoot,
            crate::command::prompts::squad_non_git_workspace(&canonical),
        );
    }
    required
}

fn approvals(
    candidate: &TaskEditorCandidate,
    engines: &Engines,
    env: &EnvSnapshot,
    local_user: bool,
) -> Vec<RequiredApproval> {
    candidate
        .create
        .as_ref()
        .map(|create| {
            required_workspace_approvals(
                create,
                &engines.git_engine,
                Some(env.cwd()).filter(|cwd| !cwd.as_os_str().is_empty()),
                local_user,
            )
        })
        .unwrap_or_default()
}

/// Resolve a locally chosen path in the caller's directory before sending it
/// to a daemon. The draft retains the text the user typed.
fn transport_candidate(
    candidate: &TaskEditorCandidate,
    env: &EnvSnapshot,
    local_user: bool,
) -> Result<TaskEditorCandidate, TaskEditorIssue> {
    let mut request = candidate.clone();
    if local_user {
        if let Some(create) = &mut request.create {
            if let TaskWorkspace::Custom(path) = &mut create.workspace {
                let requested = if path.is_relative() {
                    env.cwd().join(&*path)
                } else {
                    path.clone()
                };
                *path = std::fs::canonicalize(&requested).map_err(|error| {
                    issue(
                        TaskEditorIssueCode::Invalid,
                        TaskEditorField::Workspace,
                        format!("Cannot resolve {}: {error}", requested.display()),
                    )
                })?;
                if path.to_str().is_none() {
                    return Err(issue(
                        TaskEditorIssueCode::Invalid,
                        TaskEditorField::Workspace,
                        "Task workspace path must be valid Unicode",
                    ));
                }
            }
        }
    }
    Ok(request)
}

fn general(error: impl ToString) -> TaskEditorIssue {
    issue(
        TaskEditorIssueCode::Unavailable,
        TaskEditorField::General,
        error,
    )
}

fn merge_approvals(preview: &mut TaskEditorPreview, required: Vec<RequiredApproval>) {
    for approval in &required {
        preview.issues.push(issue(
            TaskEditorIssueCode::ApprovalRequired,
            TaskEditorField::Workspace,
            &approval.body,
        ));
    }
    preview.ok &= required.is_empty();
    preview.required_approvals = required;
}

fn saved(
    frontend: &mut dyn SquadCommandFrontend,
    task: crate::data::fs::task_store::Task,
    target: &TaskEditorTarget,
) -> SquadOutcome {
    match target {
        TaskEditorTarget::New => {
            warn_unmet_env(frontend, &task, TaskChange::Created);
            SquadOutcome::Task(task)
        }
        TaskEditorTarget::Existing { .. } => {
            warn_unmet_env(frontend, &task, TaskChange::Updated);
            SquadOutcome::Updated(task)
        }
    }
}

async fn preview_candidate(
    gateway: &dyn TaskGateway,
    view: &mut TaskEditorView,
    engines: &Engines,
    env: &EnvSnapshot,
    local_user: bool,
) {
    let request = match transport_candidate(&view.draft, env, local_user) {
        Ok(request) => request,
        Err(issue) => {
            view.preview = None;
            view.issues = vec![issue];
            return;
        }
    };
    match gateway.editor_preview(&request).await {
        Ok(mut preview) => {
            merge_approvals(&mut preview, approvals(&request, engines, env, local_user));
            if let Some(baseline) = &preview.refreshed_baseline {
                view.baseline = *baseline.clone();
                view.state = TaskEditorState::Stale;
            } else if preview
                .issues
                .iter()
                .any(|issue| issue.code == TaskEditorIssueCode::Deleted)
            {
                view.state = TaskEditorState::Deleted;
            } else if view.draft.opening_revision == view.baseline.revision {
                view.state = TaskEditorState::Editing;
            }
            view.issues = preview.issues.clone();
            view.preview = Some(preview);
        }
        Err(error) => {
            view.preview = None;
            view.issues = vec![issue(
                TaskEditorIssueCode::Transport,
                TaskEditorField::General,
                error,
            )];
        }
    }
}

pub(crate) async fn run_task_editor(
    frontend: &mut dyn SquadCommandFrontend,
    gateway: &dyn TaskGateway,
    engines: &Engines,
    env: &EnvSnapshot,
    local_user: bool,
    project: Option<ProjectLaunchRef>,
    target: TaskEditorTarget,
) -> Result<SquadOutcome, CommandError> {
    // Named-project admission has its own gateway operation. Do not fall
    // through to an ordinary directory task if that operation is unavailable.
    if project.is_some() && matches!(target, TaskEditorTarget::New) {
        return Err(CommandError::ProjectRemoteMissing {
            reason: "target squad gateway does not support admitted project tasks".into(),
        });
    }
    let baseline = gateway.editor_open(&target).await?;
    let mut view = TaskEditorView {
        draft: candidate_from_baseline(&baseline),
        baseline,
        state: TaskEditorState::Editing,
        preview: None,
        issues: Vec::new(),
        notice: None,
        focus: None,
    };
    let mut pending: Option<TaskSaveProbe> = None;
    loop {
        let action = frontend.task_editor(&view)?;
        if matches!(action, TaskEditorAction::Close) {
            return Err(CommandError::Aborted);
        }
        if matches!(view.state, TaskEditorState::Deleted) {
            continue;
        }
        if pending.is_some() && !matches!(action, TaskEditorAction::Reconcile { .. }) {
            continue;
        }
        view.notice = None;
        match action {
            TaskEditorAction::Close => unreachable!(),
            TaskEditorAction::Preview { candidate, focus } => {
                if candidate.target != target {
                    continue;
                }
                view.draft = candidate;
                view.focus = Some(focus);
                preview_candidate(gateway, &mut view, engines, env, local_user).await;
            }
            TaskEditorAction::DecidePrerequisites { candidate, focus } => {
                if candidate.target != target {
                    continue;
                }
                view.draft = candidate;
                view.focus = Some(focus);
                preview_candidate(gateway, &mut view, engines, env, local_user).await;
                if matches!(
                    view.state,
                    TaskEditorState::Deleted | TaskEditorState::Stale
                ) {
                    continue;
                }
                let plan = view
                    .baseline
                    .identity
                    .as_ref()
                    .map(|identity| {
                        TaskPrerequisitePlan::captured(
                            identity.repo_scope.clone(),
                            identity.mount_scope,
                        )
                    })
                    .or_else(|| {
                        view.preview
                            .as_ref()
                            .and_then(|preview| preview.workspace.as_ref())
                            .map(|workspace| {
                                TaskPrerequisitePlan::captured(
                                    workspace.repo_scope.clone(),
                                    workspace.mount_scope,
                                )
                            })
                    });
                let plan = plan.or_else(|| {
                    // Prerequisite decisions need the workspace, not a valid
                    // schedule or agent pool. Reuse the interview's captured
                    // scope even when other sections still need attention.
                    let request = transport_candidate(&view.draft, env, local_user).ok()?;
                    let create = request.create?;
                    if matches!(create.workspace, TaskWorkspace::Default)
                        && crate::engine::container::naming::validate_task_slug(&create.name)
                            .is_err()
                    {
                        return None;
                    }
                    let req = super::gateway::CreateTask {
                        name: create.name,
                        workspace: create.workspace,
                        mount_scope: create.mount_scope,
                        description: String::new(),
                        interval_secs: view.baseline.interval_secs,
                        agent: None,
                        model: None,
                        overlays: Vec::new(),
                        agents_to_models: Default::default(),
                        prerequisites: None,
                    };
                    super::commands::new_task_prerequisite_plan(&req, &engines.git_engine, env)
                        .ok()
                        .flatten()
                });
                match ask_task_prerequisites(
                    frontend,
                    engines,
                    local_user,
                    plan.as_ref(),
                    env,
                    false,
                ) {
                    Ok(Some(policy)) => {
                        let stored = match &view.draft.prerequisites {
                            Change::Set(policy) => Some(policy),
                            Change::Keep => view.baseline.prerequisites.as_ref(),
                        };
                        view.draft.prerequisites = Change::Set(stored.map_or_else(
                            || policy.clone(),
                            |stored| reviewed_task_policy(stored, &policy),
                        ));
                    }
                    // Leaving the questions decides nothing; it is not a problem
                    // with the draft.
                    Ok(None) | Err(CommandError::Aborted) => {}
                    Err(error) => view.issues = vec![general(error)],
                }
                view.preview = None;
            }
            TaskEditorAction::Save { candidate } => {
                if candidate.target != target {
                    continue;
                }
                if !matches!(view.state, TaskEditorState::Editing)
                    || candidate != view.draft
                    || !view.preview.as_ref().is_some_and(|preview| preview.ok)
                {
                    view.draft = candidate;
                    view.preview = None;
                    view.issues = vec![general("Preview the whole draft before saving")];
                    continue;
                }
                let request = match transport_candidate(&candidate, env, local_user) {
                    Ok(request) => request,
                    Err(issue) => {
                        view.preview = None;
                        view.issues = vec![issue];
                        continue;
                    }
                };
                let required = approvals(&request, engines, env, local_user);
                if !required.is_empty() {
                    if let Some(preview) = &mut view.preview {
                        merge_approvals(preview, required);
                        view.issues = preview.issues.clone();
                    }
                    continue;
                }
                if let Some(TaskCreateDraft {
                    workspace: TaskWorkspace::Custom(path),
                    ..
                }) = request.create.as_ref()
                {
                    if local_user
                        && view
                            .preview
                            .as_ref()
                            .and_then(|preview| preview.workspace.as_ref())
                            .is_none_or(|workspace| &workspace.repo_scope != path)
                    {
                        view.preview = None;
                        view.issues = vec![issue(
                            TaskEditorIssueCode::ApprovalRequired,
                            TaskEditorField::Workspace,
                            "The workspace changed since preview. Review the resolved path again.",
                        )];
                        continue;
                    }
                }
                view.preview = None;
                let save = TaskEditorSave {
                    save_id: TaskSaveId::new(),
                    candidate: request,
                };
                match gateway.editor_save(&save).await {
                    Ok(TaskSaveOutcome::Saved { task, .. }) => {
                        return Ok(saved(frontend, task, &target))
                    }
                    Ok(TaskSaveOutcome::Refused { issues }) => view.issues = issues,
                    Ok(TaskSaveOutcome::Conflict { baseline }) => {
                        view.baseline = *baseline;
                        view.state = TaskEditorState::Stale;
                        view.issues = vec![issue(TaskEditorIssueCode::Stale, TaskEditorField::Revision, "The task changed. Review the retained draft against the latest definition.")];
                    }
                    Ok(TaskSaveOutcome::Deleted) => view.state = TaskEditorState::Deleted,
                    Err(
                        error @ CommandError::DaemonHttpStatus {
                            status: 400..=499, ..
                        },
                    ) => view.issues = vec![general(error)],
                    result => {
                        let message = match result {
                            Ok(TaskSaveOutcome::Uncertain { message, .. }) => message,
                            Err(error) => error.to_string(),
                            _ => unreachable!(),
                        };
                        view.state = TaskEditorState::Uncertain { message };
                        pending = Some(TaskSaveProbe {
                            save_id: save.save_id,
                            target: target.clone(),
                        });
                    }
                }
            }
            TaskEditorAction::Reconcile { candidate } => {
                if candidate.target != target || pending.is_none() {
                    continue;
                }
                view.draft = candidate;
            }
        }
        if let Some(probe) = &pending {
            match gateway.editor_reconcile(probe).await {
                Ok(TaskSaveReconciliation::Applied { task, .. }) => {
                    return Ok(saved(frontend, task, &target))
                }
                Ok(TaskSaveReconciliation::NotApplied { baseline, deleted }) => {
                    pending = None;
                    view.preview = None;
                    view.state = if deleted {
                        TaskEditorState::Deleted
                    } else if let Some(baseline) = baseline {
                        view.baseline = *baseline;
                        if view.draft.opening_revision != view.baseline.revision {
                            TaskEditorState::Stale
                        } else {
                            TaskEditorState::Editing
                        }
                    } else {
                        TaskEditorState::Editing
                    };
                    view.notice = Some("The save could not be confirmed as applied. Review the retained draft before saving again.".into());
                }
                Ok(TaskSaveReconciliation::Pending { message }) => {
                    view.state = TaskEditorState::Uncertain { message }
                }
                Err(error) => {
                    view.state = TaskEditorState::Uncertain {
                        message: error.to_string(),
                    }
                }
            }
        }
    }
}
