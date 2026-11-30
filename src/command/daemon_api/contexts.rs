//! Typed daemon entry points for the keyed repo context routes, the project
//! context routes and a push command's context changes. Thin: every rule lives
//! in `command::context::{repo_api, project_api, change_tracker}`.
use crate::{
    command::{
        context::{
            change_tracker::ContextChangeTracker, project_api::ProjectContextService,
            repo_api::RepoContextService, ContextApiError,
        },
        daemon_api::{worker::WorkerApi, DaemonApi},
    },
    data::{
        context::{ContextChange, ContextFileMeta, WriteOutcome},
        fs::context_dirs::ContextDirResolver,
        ids::CommandId,
        project::{AuthorizedProjectAccess, ProjectAction},
    },
};
use std::sync::atomic::AtomicBool;
fn service(api: &DaemonApi) -> Result<RepoContextService, ContextApiError> {
    Ok(RepoContextService::new(ContextDirResolver::from_env(
        api.runtime.config().env(),
    )?))
}
pub fn list(
    api: &DaemonApi,
    key: &str,
    cancelled: &AtomicBool,
) -> Result<Vec<ContextFileMeta>, ContextApiError> {
    service(api)?.list(key, cancelled)
}
pub fn get(
    api: &DaemonApi,
    key: &str,
    path: &str,
) -> Result<(Vec<u8>, ContextFileMeta), ContextApiError> {
    service(api)?.get(key, path)
}
pub fn put(
    api: &DaemonApi,
    key: &str,
    path: &str,
    bytes: &[u8],
    if_match: Option<&str>,
) -> Result<(ContextFileMeta, WriteOutcome), ContextApiError> {
    service(api)?.put(key, path, bytes, if_match)
}
pub fn delete(
    api: &DaemonApi,
    key: &str,
    path: &str,
    if_match: Option<&str>,
) -> Result<(), ContextApiError> {
    service(api)?.delete(key, path, if_match)
}
fn project_service(api: &DaemonApi) -> Result<ProjectContextService, ContextApiError> {
    Ok(ProjectContextService::new(ContextDirResolver::from_env(
        api.runtime.config().env(),
    )?))
}
/// The caller constructs `access` for this request, after checking the
/// principal's visibility of the project and every binding.
pub fn project_list(
    api: &DaemonApi,
    access: &AuthorizedProjectAccess,
    cancelled: &AtomicBool,
) -> Result<Vec<ContextFileMeta>, ContextApiError> {
    project_service(api)?.list(access, cancelled)
}
pub fn project_get(
    api: &DaemonApi,
    access: &AuthorizedProjectAccess,
    path: &str,
) -> Result<(Vec<u8>, ContextFileMeta), ContextApiError> {
    project_service(api)?.get(access, path)
}
pub fn project_put(
    api: &DaemonApi,
    access: &AuthorizedProjectAccess,
    path: &str,
    bytes: &[u8],
    if_match: Option<&str>,
) -> Result<(ContextFileMeta, WriteOutcome), ContextApiError> {
    project_service(api)?.put(access, path, bytes, if_match)
}
pub fn project_delete(
    api: &DaemonApi,
    access: &AuthorizedProjectAccess,
    path: &str,
    if_match: Option<&str>,
) -> Result<(), ContextApiError> {
    project_service(api)?.delete(access, path, if_match)
}
/// A push command's changes to its project's context. `access` must grant
/// `ContextRead` on the project of the command's session.
pub fn command_project_changes(
    api: &WorkerApi,
    id: &CommandId,
    access: &AuthorizedProjectAccess,
    cancelled: &AtomicBool,
) -> Result<Vec<ContextChange>, ContextApiError> {
    let command = api
        .store
        .get_command(id.as_str())?
        .ok_or_else(|| ContextApiError::CommandNotFound("command not found".into()))?;
    let project = api
        .store
        .get_session(&command.session_id)?
        .and_then(|session| session.project_id);
    if access.action() != ProjectAction::ContextRead
        || project.as_deref() != Some(access.project_id().to_string().as_str())
    {
        return Err(ContextApiError::Forbidden(
            "project context access is not authorized".into(),
        ));
    }
    let resolver = worker_resolver(api)?;
    let live = crate::command::context::change_tracker::live_project_dir(&command.id);
    ContextChangeTracker::project_changes_for(
        &api.paths,
        &resolver,
        &command,
        live.as_deref(),
        cancelled,
    )
}
fn worker_resolver(api: &WorkerApi) -> Result<ContextDirResolver, ContextApiError> {
    let config = api.live_config.read().expect("worker config lock");
    let config = config
        .as_ref()
        .ok_or_else(|| ContextApiError::Unavailable("worker configuration unavailable".into()))?;
    Ok(ContextDirResolver::from_env(config.env())?)
}
pub fn command_changes(
    api: &WorkerApi,
    id: &CommandId,
    cancelled: &AtomicBool,
) -> Result<Vec<ContextChange>, ContextApiError> {
    let command = api
        .store
        .get_command(id.as_str())?
        .ok_or_else(|| ContextApiError::CommandNotFound("command not found".into()))?;
    let resolver = worker_resolver(api)?;
    let live = crate::command::context::change_tracker::live_dir(&command.id);
    ContextChangeTracker::changes_for(&api.paths, &resolver, &command, live.as_deref(), cancelled)
}
