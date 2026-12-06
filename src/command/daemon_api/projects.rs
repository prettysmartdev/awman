//! Typed `/v1/projects` operations (WI 0045 §11.4). The HTTP layer only
//! decodes requests and maps `ProjectOpError::http_status`; every decision
//! is made by [`ProjectOperations`].
//!
//! Callers: the owner (local socket) is the local owner; a browser primary
//! may bind only directories inside the daemon's launch contexts; an API key
//! may bind only directories its worker workdir policy admits. Approve and
//! delete are local-owner only.
use crate::data::project::ProjectErrorCode;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::command::project::lease_reconcile::LeaseReconciler;
use crate::command::project::ops::{revision_from_wire, ProjectOpError, ProjectOperations};
use crate::command::project::session::BindingAuthorizer;
use crate::command::session_create::SessionCreatePolicy;
use crate::data::config::env::EnvSnapshot;
use crate::data::frontend_protocol::{
    ProjectDraftWire, ProjectEditWire, ProjectListWire, ProjectNextStep, ProjectValidationWire,
    ProjectViewWire,
};
use crate::data::project::{ProjectId, ProjectStore, SetupSource};
use crate::engine::agent_runtime::AgentRuntimeEngine;
use crate::engine::git::GitEngine;

/// Who is calling the HTTP project routes.
pub enum ProjectCaller {
    Owner,
    /// Browser: the daemon's launch-context roots.
    Browser {
        roots: Vec<PathBuf>,
    },
    /// API key: the worker's workdir allowlist.
    ApiKey {
        workdirs: Vec<PathBuf>,
        workdir_roots: Vec<PathBuf>,
        clone_base: PathBuf,
    },
}

/// `POST /v1/projects`. `run_audit` is the explicit unattended opt-in for
/// the Dockerfile refresh agent; it is never implied.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateProjectRequest {
    #[serde(flatten)]
    pub draft: ProjectDraftWire,
    #[serde(default)]
    pub run_audit: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateProjectResponse {
    pub project: ProjectViewWire,
    /// Follow-up steps a frontend should offer (`first_tab`, `refresh_audit`).
    pub next: Vec<ProjectNextStep>,
    /// When `run_audit` was requested: the catalogue command the caller
    /// submits in a project tab to run the audit (`project setup --audit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_command: Option<Vec<String>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditProjectRequest {
    pub revision: String,
    pub edit: ProjectEditWire,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionRequest {
    pub revision: String,
}

/// The audit command a project-owned creation offers (D21).
pub fn refresh_audit_command() -> Vec<String> {
    vec!["project".into(), "setup".into(), "--audit".into()]
}

pub struct ProjectsApi<'a> {
    store: ProjectStore,
    env: &'a EnvSnapshot,
    git: &'a GitEngine,
    caller: ProjectCaller,
    reconciler: Option<LeaseReconciler>,
}

impl<'a> ProjectsApi<'a> {
    pub fn new(
        env: &'a EnvSnapshot,
        git: &'a GitEngine,
        caller: ProjectCaller,
    ) -> Result<Self, ProjectOpError> {
        let store = ProjectStore::from_env(env).map_err(|e| {
            ProjectOpError::new(ProjectErrorCode::ProjectUnavailable, e.to_string())
        })?;
        Ok(Self {
            store,
            env,
            git,
            caller,
            reconciler: None,
        })
    }

    /// Reconcile crashed project uses against `runtime` before a mutation.
    /// Without it, markers are only cleared by startup reconciliation.
    pub fn with_runtime(
        mut self,
        runtime: Arc<dyn AgentRuntimeEngine>,
    ) -> Result<Self, ProjectOpError> {
        self.reconciler = Some(LeaseReconciler::new(self.env, runtime).map_err(|e| {
            ProjectOpError::new(ProjectErrorCode::ProjectUnavailable, e.to_string())
        })?);
        Ok(self)
    }

    fn with_ops<T>(&self, f: impl FnOnce(&ProjectOperations<'_>) -> T) -> T {
        let policy;
        let authorizer = match &self.caller {
            ProjectCaller::Owner => BindingAuthorizer::LocalOwner,
            ProjectCaller::Browser { roots } => BindingAuthorizer::LaunchContext { roots },
            ProjectCaller::ApiKey {
                workdirs,
                workdir_roots,
                clone_base,
            } => {
                policy = SessionCreatePolicy::new(workdirs.clone(), clone_base.clone())
                    .with_workdir_roots(workdir_roots.clone());
                BindingAuthorizer::ApiPolicy {
                    policy: &policy,
                    git: self.git,
                }
            }
        };
        let mut ops = ProjectOperations::new(&self.store, self.git, self.env, authorizer);
        if let Some(reconciler) = &self.reconciler {
            ops = ops.with_reconciler(reconciler);
        }
        f(&ops)
    }

    pub fn list(&self) -> ProjectListWire {
        self.with_ops(|ops| ops.list().to_wire(ops.authorizer()))
    }
    pub fn get(&self, id: ProjectId) -> Result<ProjectViewWire, ProjectOpError> {
        self.with_ops(|ops| ops.show(id).map(|v| v.to_wire(ops.authorizer())))
    }
    pub fn validate(&self, draft: ProjectDraftWire) -> ProjectValidationWire {
        self.with_ops(|ops| ops.validate(&draft.into()).to_wire())
    }
    pub fn create(
        &self,
        request: CreateProjectRequest,
    ) -> Result<CreateProjectResponse, ProjectOpError> {
        let run_audit = request.run_audit;
        if run_audit && request.draft.setup_source != SetupSource::Project {
            return Err(ProjectOpError::new(
                ProjectErrorCode::ProjectSetupNotProjectOwned,
                "the Dockerfile refresh agent runs only for project-owned setup",
            ));
        }
        self.with_ops(|ops| {
            let view = ops.create(&request.draft.into())?;
            let project_owned = view.record.metadata.setup_source == SetupSource::Project;
            let mut next = vec![ProjectNextStep::FirstTab];
            if project_owned {
                next.push(ProjectNextStep::RefreshAudit);
            }
            Ok(CreateProjectResponse {
                project: view.to_wire(ops.authorizer()),
                next,
                audit_command: (run_audit && project_owned).then(refresh_audit_command),
            })
        })
    }
    pub fn edit(
        &self,
        id: ProjectId,
        request: EditProjectRequest,
    ) -> Result<ProjectViewWire, ProjectOpError> {
        self.with_ops(|ops| {
            ops.edit(
                id,
                &revision_from_wire(&request.revision),
                request.edit.into(),
            )
            .map(|v| v.to_wire(ops.authorizer()))
        })
    }
    pub fn approve(
        &self,
        id: ProjectId,
        request: RevisionRequest,
    ) -> Result<ProjectViewWire, ProjectOpError> {
        self.with_ops(|ops| {
            ops.approve(id, &revision_from_wire(&request.revision))
                .map(|v| v.to_wire(ops.authorizer()))
        })
    }
    pub fn delete(&self, id: ProjectId, revision: &str) -> Result<(), ProjectOpError> {
        self.with_ops(|ops| ops.delete(id, &revision_from_wire(revision)))
    }
}

// ─── WI 0118: project editor and approval review ────────────────────────────
//
// The HTTP routes and the frame protocol call these; the policy is in
// `command::project::editor` and `command::project::approval_diff`.
impl ProjectsApi<'_> {
    pub fn editor_open(
        &self,
        id: ProjectId,
    ) -> Result<crate::data::project::ProjectEditorBaseline, ProjectOpError> {
        self.with_ops(|ops| crate::command::project::editor::ProjectEditor::new(ops).open(id))
    }
    pub fn editor_preview(
        &self,
        id: ProjectId,
        candidate: crate::data::project::ProjectEditorCandidate,
    ) -> Result<crate::data::project::ProjectEditorPreview, ProjectOpError> {
        self.with_ops(|ops| {
            crate::command::project::editor::ProjectEditor::new(ops).preview(id, &candidate)
        })
    }
    pub fn editor_save(
        &self,
        id: ProjectId,
        candidate: crate::data::project::ProjectEditorCandidate,
    ) -> Result<crate::data::project::ProjectBatchSave, ProjectOpError> {
        self.with_ops(|ops| {
            crate::command::project::editor::ProjectEditor::new(ops).save(id, &candidate)
        })
    }
    pub fn approval_review(
        &self,
        id: ProjectId,
    ) -> Result<crate::data::project::ProjectBindingDiff, ProjectOpError> {
        self.with_ops(|ops| {
            crate::command::project::approval_diff::ApprovalReview::new(ops).review(id)
        })
    }
}
