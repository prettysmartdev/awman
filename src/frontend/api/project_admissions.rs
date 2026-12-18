//! `POST /v1/projects/{id}/admissions` HTTP translation (WI 0118, F07/L1–L3).
//!
//! Decisions live in `command::project::admission`; this file decodes the
//! request, names the authenticated caller and maps the result to a status.
//! The token appears only in the success body: never in a log line, an error
//! or a header.
use super::error::ApiError;
use super::routes::AppState;
use crate::command::error::CommandError;
use crate::command::project::admission::{AdmissionCaller, ProjectAdmissions};
use crate::data::daemon_state::Principal;
use crate::data::project::ProjectErrorCode;
use crate::data::project::{admission::ProjectAdmissionRequest, ProjectId};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodFilter, MethodRouter},
    Json,
};
use std::sync::Arc;

pub(super) fn route(filter: MethodFilter) -> MethodRouter<Arc<AppState>> {
    axum::routing::on(filter, handle)
}

async fn handle(
    axum::Extension(principal): axum::Extension<Principal>,
    State(state): State<Arc<AppState>>,
    axum::Extension(listener): axum::Extension<crate::data::daemon_state::CommandListener>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let Ok(project) = id.parse::<ProjectId>() else {
        return ApiError::request_not_found("project not found").into_response();
    };
    let caller = AdmissionCaller {
        principal: principal.audit_id().to_string(),
        local_owner: matches!(principal, Principal::Owner)
            && listener == crate::data::daemon_state::CommandListener::Local,
    };
    let service = ProjectAdmissions::new(caller);
    let result = if let Ok(request) = serde_json::from_slice::<ProjectAdmissionRequest>(&body) {
        service.issue(&state, project, request).await.and_then(|r| {
            serde_json::to_value(r)
                .map(|body| (StatusCode::CREATED, body))
                .map_err(|_| CommandError::Other("admission response unavailable".into()))
        })
    } else if let Ok(request) =
        serde_json::from_slice::<crate::data::project::admission::ProjectEnqueueRequest>(&body)
    {
        service
            .enqueue(&state, project, request)
            .await
            .map(|body| (StatusCode::ACCEPTED, body))
    } else if let Ok(request) =
        serde_json::from_slice::<crate::data::project::admission::ProjectRevokeRequest>(&body)
    {
        service
            .revoke(&state, project, request)
            .map(|body| (StatusCode::OK, body))
    } else {
        return ApiError::invalid_request("invalid project admission request").into_response();
    };
    match result {
        Ok((status, response)) => (status, Json(response)).into_response(),
        // A refusal is the caller's problem and carries a stable, static
        // message. Anything else (private storage, I/O) is the target's, and
        // its text may name private host paths: report a fixed message.
        Err(error @ CommandError::Project(_)) => ApiError {
            details: None,
            status: StatusCode::BAD_REQUEST,
            code: error.code().into(),
            message: error.to_string(),
        }
        .into_response(),
        Err(error) => {
            tracing::warn!(target: "awman::admission", %error, "project admission failed");
            ApiError {
                details: None,
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: ProjectErrorCode::ProjectAdmissionUnavailable
                    .as_str()
                    .into(),
                message: "project admission is unavailable on this target".into(),
            }
            .into_response()
        }
    }
}
