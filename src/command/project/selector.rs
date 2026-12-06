//! The shared `--project <name|id>` selector on `chat`, `exec prompt`,
//! `exec workflow`, `ready` and `init` (WI 0118, F11).
//!
//! `Dispatch::run_command` calls [`ProjectSelector::apply`] on the session
//! before it pins the project, for every command. Commands without the flag,
//! and invocations that do not pass it, are unchanged. Resolution rules:
//! local owner only (a browser, API key or relay is refused); the current
//! membership is honoured (a session that already belongs to another
//! project is never moved); an unknown, ambiguous, unapproved or otherwise
//! unavailable selector is an error and never falls back to Default. The
//! pin that follows authorizes every binding exactly as a project tab does.
use crate::command::{
    dispatch::catalogue::{CommandSpec, FrontendKind},
    error::CommandError,
};
use crate::data::project::ProjectErrorCode;
use crate::data::project::{
    BindingSource, ProjectMembership, ProjectRecord, ProjectStatus, ProjectStore, ProjectStoreError,
};
use crate::data::session::Session;

/// The long name of the selector flag.
pub const PROJECT_SELECTOR_FLAG: &str = "project";

/// The canonical command paths that take the selector. `config --project`
/// is a different flag with its own scope semantics and is not one of them.
pub const PROJECT_SELECTOR_ROUTES: &[&[&str]] = &[
    &["chat"],
    &["exec", "prompt"],
    &["exec", "workflow"],
    &["ready"],
    &["init"],
];

/// One invocation's selector resolution.
pub struct ProjectSelector<'a> {
    /// The canonical path being run.
    pub path: &'a [&'a str],
    /// The catalogue leaf being run.
    pub spec: &'a CommandSpec,
    pub frontend: FrontendKind,
    /// Whether this dispatch acts with the local owner's project authority.
    pub local_owner: bool,
}

fn refuse(code: ProjectErrorCode, message: impl Into<String>) -> CommandError {
    CommandError::Project(crate::command::error::ProjectOpErrorData {
        code,
        message: message.into(),
    })
}

impl ProjectSelector<'_> {
    /// Whether this leaf is a selector route that declares the flag.
    pub fn declared(&self) -> bool {
        PROJECT_SELECTOR_ROUTES.contains(&self.path)
            && self
                .spec
                .flags
                .iter()
                .any(|flag| flag.long == PROJECT_SELECTOR_FLAG)
    }

    /// Apply `--project` to `session` for this invocation. `value` reads the
    /// flag from the frontend and is called only when the leaf declares it.
    pub fn apply(
        &self,
        session: &mut Session,
        value: &dyn Fn() -> Result<Option<String>, CommandError>,
    ) -> Result<(), CommandError> {
        if !self.declared() {
            return Ok(());
        }
        let Some(selector) = value()?.map(|s| s.trim().to_string()) else {
            return Ok(());
        };
        if selector.is_empty() {
            return Err(refuse(
                ProjectErrorCode::ProjectSelectorInvalid,
                "--project needs a project name or ID",
            ));
        }
        // A local-owner CLI option: the person runs awman in a shell on this
        // machine with the owner's project authority. A TUI tab is moved into
        // a project by opening a project tab, never by a flag; a browser, API
        // key or relay never gets it.
        let local_frontend = matches!(self.frontend, FrontendKind::Cli);
        if !local_frontend || !self.local_owner {
            return Err(refuse(
                ProjectErrorCode::ProjectBindingUnauthorized,
                "--project is a local-owner option: run the `awman` command from a shell on the \
                 machine that owns the project",
            ));
        }
        let store = ProjectStore::from_env(session.env())?;
        let record = resolve(&store, &selector)?;
        if record.status != ProjectStatus::Ready {
            return Err(CommandError::ProjectNeedsApproval {
                name: record.metadata.name.to_string(),
            });
        }
        if let Some(current) = session.project_membership() {
            if current.project_id == record.metadata.id {
                // Already this project: the normal pin follows.
                return Ok(());
            }
            return Err(refuse(
                ProjectErrorCode::ProjectSelectorConflict,
                format!(
                    "this session already belongs to another project; --project {} cannot move it",
                    record.metadata.name
                ),
            ));
        }
        let membership = ProjectMembership {
            project_id: record.metadata.id,
            primary: primary_for(&record, session.working_dir()),
            subdir: None,
        };
        session
            .set_project_membership(membership)
            .map_err(|e| refuse(ProjectErrorCode::ProjectUnavailable, e.to_string()))
    }
}

/// Resolve `selector` as a UUID first, then as a display or directory name.
/// Ambiguity, malformed records and "not found" are errors.
pub fn resolve(store: &ProjectStore, selector: &str) -> Result<ProjectRecord, CommandError> {
    let found = match selector.parse() {
        Ok(id) => store.find(id),
        Err(_) => store.find_by_name(selector),
    };
    found.map_err(|e| match e {
        // Two records claiming one name are listed as conflicts, not found:
        // say so instead of "not found".
        ProjectStoreError::NotFound(_)
            if store.discover().malformed.iter().any(|m| {
                matches!(&m.error, ProjectStoreError::NameConflict(n)
                    if n.to_lowercase() == selector.to_lowercase())
            }) =>
        {
            CommandError::ProjectUnavailable {
                name: selector.to_string(),
                code: ProjectErrorCode::ProjectNameConflict,
                reason: format!(
                    "more than one project is named {selector}; select it by ID (see `awman project list`)"
                ),
            }
        }
        ProjectStoreError::NotFound(_) => CommandError::ProjectNotFound {
            name: selector.to_string(),
        },
        ProjectStoreError::NeedsApproval(_) => CommandError::ProjectNeedsApproval {
            name: selector.to_string(),
        },
        e => CommandError::ProjectUnavailable {
            name: selector.to_string(),
            code: e.code(),
            reason: e.to_string(),
        },
    })
}

/// The binding that contains `cwd` (the invocation starts there), else the
/// project's default primary.
fn primary_for(
    record: &ProjectRecord,
    cwd: &std::path::Path,
) -> crate::data::project::RepoBindingId {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    record
        .metadata
        .repos
        .iter()
        .find(|r| matches!(&r.source, BindingSource::Local { root } if cwd.starts_with(root)))
        .map_or(record.metadata.primary_repo_id, |r| r.id)
}
