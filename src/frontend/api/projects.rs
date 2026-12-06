//! `/v1/projects*` HTTP translation (WI 0045). Decisions live in
//! `command::daemon_api::projects`; this file decodes, picks the caller and
//! maps errors to statuses. Error bodies carry per-field `issues` so a
//! wizard keeps its input.
use super::error::ApiError;
use crate::command::daemon_api::projects::{
    CreateProjectRequest, EditProjectRequest, ProjectCaller, ProjectsApi, RevisionRequest,
};
use crate::command::daemon_api::{DaemonApi, Operation};
use crate::command::project::ops::ProjectOpError;
use crate::data::daemon_state::Principal;
use crate::data::project::ProjectErrorCode;
use crate::data::project::ProjectId;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use std::{collections::HashMap, sync::Arc};

pub fn is_project_operation(op: Operation) -> bool {
    matches!(
        op,
        Operation::EngineProjectsList
            | Operation::EngineProjectsValidate
            | Operation::EngineProjectsCreate
            | Operation::EngineProjectsGet
            | Operation::EngineProjectsEdit
            | Operation::EngineProjectsApprove
            | Operation::EngineProjectsDelete
            | Operation::EngineProjectsEditorOpen
            | Operation::EngineProjectsEditorPreview
            | Operation::EngineProjectsEditorSave
            | Operation::EngineProjectsApprovalReview
    )
}

fn op_error(e: ProjectOpError) -> Response {
    let status = StatusCode::from_u16(e.http_status()).unwrap_or(StatusCode::BAD_REQUEST);
    let issues: Vec<_> = e.issues.iter().map(|i| i.to_wire()).collect();
    (
        status,
        Json(serde_json::json!({
            "error": { "code": e.code, "message": e.message, "issues": issues }
        })),
    )
        .into_response()
}

fn caller(api: &DaemonApi, principal: Option<&Principal>, browser: bool) -> ProjectCaller {
    if browser {
        let roots = api
            .runtime
            .engine_host()
            .launch_contexts()
            .list()
            .map(|list| list.items.into_iter().map(|c| c.record.root).collect())
            .unwrap_or_default();
        return ProjectCaller::Browser { roots };
    }
    match principal {
        None | Some(Principal::Owner) => ProjectCaller::Owner,
        Some(_) => {
            let (workdirs, workdir_roots, clone_base) = api
                .worker
                .as_ref()
                .map(|w| {
                    (
                        w.workdirs.clone(),
                        w.workdir_roots.clone(),
                        w.paths.session_dir("project-clone"),
                    )
                })
                .unwrap_or_default();
            ProjectCaller::ApiKey {
                workdirs,
                workdir_roots,
                clone_base,
            }
        }
    }
}

pub(super) fn handle(
    api: &Arc<DaemonApi>,
    op: Operation,
    principal: Option<&Principal>,
    browser: bool,
    params: &HashMap<String, String>,
    pairs: &[(String, String)],
    body: &[u8],
) -> Response {
    // The daemon's own environment (configured homes), never the caller's.
    let git = api.engines.git_engine.clone();
    let env = git.env().clone();
    let projects = match ProjectsApi::new(&env, &git, caller(api, principal, browser))
        .and_then(|p| p.with_runtime(api.engines.runtime.clone()))
    {
        Ok(p) => p,
        Err(e) => return op_error(e),
    };
    macro_rules! decode {
        ($t:ty) => {
            match serde_json::from_slice::<$t>(body) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(
                        ApiError::invalid_request(format!("invalid project request: {e}"))
                            .into_response(),
                    )
                }
            }
        };
    }
    let id = || {
        params
            .get("id")
            .and_then(|s| s.parse::<ProjectId>().ok())
            .ok_or_else(|| {
                ProjectOpError::new(ProjectErrorCode::ProjectNotFound, "project not found")
            })
    };
    let result: Result<Response, ProjectOpError> = (|| match op {
        Operation::EngineProjectsList => Ok(Json(projects.list()).into_response()),
        Operation::EngineProjectsValidate => Ok(Json(
            projects.validate(decode!(crate::data::frontend_protocol::ProjectDraftWire)),
        )
        .into_response()),
        Operation::EngineProjectsCreate => {
            let created = projects.create(decode!(CreateProjectRequest))?;
            Ok((StatusCode::CREATED, Json(created)).into_response())
        }
        Operation::EngineProjectsGet => Ok(Json(projects.get(id()?)?).into_response()),
        Operation::EngineProjectsEdit => {
            Ok(Json(projects.edit(id()?, decode!(EditProjectRequest))?).into_response())
        }
        Operation::EngineProjectsApprove => {
            Ok(Json(projects.approve(id()?, decode!(RevisionRequest))?).into_response())
        }
        Operation::EngineProjectsDelete => {
            let revision = pairs
                .iter()
                .find(|(k, _)| k == "revision")
                .map(|(_, v)| v.clone())
                .ok_or_else(|| {
                    ProjectOpError::new(
                        ProjectErrorCode::InvalidRequest,
                        "`?revision=` is required",
                    )
                })?;
            projects.delete(id()?, &revision)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        // WI 0118: project editor and approval review.
        Operation::EngineProjectsEditorOpen => {
            Ok(Json(projects.editor_open(id()?)?).into_response())
        }
        Operation::EngineProjectsEditorPreview => Ok(Json(
            projects
                .editor_preview(id()?, decode!(crate::data::project::ProjectEditorCandidate))?,
        )
        .into_response()),
        Operation::EngineProjectsEditorSave => Ok(Json(
            projects.editor_save(id()?, decode!(crate::data::project::ProjectEditorCandidate))?,
        )
        .into_response()),
        Operation::EngineProjectsApprovalReview => {
            Ok(Json(projects.approval_review(id()?)?).into_response())
        }
        _ => Err(ProjectOpError::new(
            ProjectErrorCode::NotFound,
            "not a project operation",
        )),
    })();
    result.unwrap_or_else(op_error)
}
