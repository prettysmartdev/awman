//! `project create|list|show|edit|approve|delete` (WI 0118, F11).
//!
//! Owner-local commands over [`super::ops::ProjectOperations`],
//! [`super::editor::ProjectEditor`] and [`super::approval_diff::ApprovalReview`].
//! They never reimplement validation, authorization or persistence. The CLI
//! is non-interactive: `approve` and `delete` print what they would do and
//! commit only with `--yes`; every mutation names the revision it started
//! from (`--revision`, or the revision this invocation read and showed).
use super::approval_diff::ApprovalReview;
use super::editor::{candidate_from_baseline, ProjectEditor};
use super::ops::{
    revision_from_wire, ProjectDraft, ProjectOpError, ProjectOperations, RepoDraft, RepoDraftSource,
};
use super::session::BindingAuthorizer;
use crate::command::{
    dispatch::{BuildContext, CommandFrontend},
    error::{CommandError, ProjectOpErrorData},
};
use crate::data::config::env::EnvSnapshot;
use crate::data::frontend_protocol::{
    ProjectListWire, ProjectViewWire, RepoDraftSourceWire, RepoDraftWire,
};
use crate::data::project::{
    BindingMountScope, CandidateConfigChange, CandidatePrimary, CandidateRepo, ProjectBatchSave,
    ProjectBindingDiff, ProjectEditorIssue, ProjectEditorPreview, ProjectRecord, ProjectStore,
    SetupSource,
};
use crate::engine::git::GitEngine;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;

/// What one leaf asks for, parsed from the catalogue flags and arguments.
#[derive(Debug, Clone)]
pub enum ProjectManageRequest {
    List,
    Show {
        project: String,
    },
    Create {
        name: String,
        /// `(slug, path, mount scope)` in order.
        repos: Vec<(Option<String>, PathBuf, Option<BindingMountScope>)>,
        primary: Option<String>,
        setup_source: SetupSource,
        default_agent: Option<String>,
    },
    Edit {
        project: String,
        revision: Option<String>,
        name: Option<String>,
        add: Vec<(Option<String>, PathBuf, Option<BindingMountScope>)>,
        remove: Vec<String>,
        primary: Option<String>,
        setup_source: Option<SetupSource>,
        mount_scope: Vec<(String, BindingMountScope)>,
        config: Vec<CandidateConfigChange>,
        dry_run: bool,
    },
    Approve {
        project: String,
        revision: Option<String>,
        yes: bool,
    },
    Delete {
        project: String,
        revision: Option<String>,
        yes: bool,
    },
}

/// One `project <leaf>` invocation.
pub struct ProjectManageCommand {
    request: ProjectManageRequest,
    env: EnvSnapshot,
    git: Arc<GitEngine>,
    runtime: Option<Arc<dyn crate::engine::agent_runtime::AgentRuntimeEngine>>,
    /// Whether the dispatcher acts with the local owner's project authority.
    local_owner: bool,
    /// The invocation's working directory (relative paths in `--primary`).
    cwd: PathBuf,
}

/// The typed result of one management command.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectManageView {
    List {
        projects: ProjectListWire,
    },
    Show {
        project: Box<ProjectViewWire>,
        project_dir: String,
        /// For a project that needs approval: the binding review.
        #[serde(skip_serializing_if = "Option::is_none")]
        review: Option<Box<ProjectBindingDiff>>,
    },
    Created {
        project: Box<ProjectViewWire>,
    },
    /// `edit --dry-run`: what a save would change; nothing was written.
    EditPreview {
        preview: ProjectEditorPreview,
    },
    Edited {
        project: Box<ProjectViewWire>,
        preview: ProjectEditorPreview,
    },
    /// `approve` without `--yes`: the review only.
    ApprovalReview {
        name: String,
        review: Box<ProjectBindingDiff>,
    },
    Approved {
        project: Box<ProjectViewWire>,
        review: Box<ProjectBindingDiff>,
    },
    /// `delete` without `--yes`: what would be removed.
    DeletePlan {
        name: String,
        project_dir: String,
        revision: String,
        repositories: Vec<String>,
    },
    Deleted {
        name: String,
        project_dir: String,
        repositories: Vec<String>,
    },
}

/// What a management command produced; rendered by
/// `frontend::cli::per_command::project`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProjectManageOutcome {
    /// The leaf that ran.
    pub action: String,
    /// The typed result, already filtered for the caller (JSON form).
    pub result: serde_json::Value,
    /// The typed result.
    #[serde(skip)]
    pub view: Option<ProjectManageView>,
}

fn invalid(code: &'static str, message: impl Into<String>) -> CommandError {
    CommandError::Project(ProjectOpErrorData {
        code,
        message: message.into(),
    })
}

/// `[SLUG=]PATH` → `(slug, path)`.
fn repo_arg(raw: &str) -> (Option<String>, PathBuf) {
    match raw.split_once('=') {
        Some((slug, path)) if !slug.is_empty() && !slug.contains('/') && !path.is_empty() => {
            (Some(slug.to_string()), PathBuf::from(path))
        }
        _ => (None, PathBuf::from(raw)),
    }
}

/// A relative path is relative to the invocation's working directory (the
/// session's, never the process environment).
fn absolute(path: PathBuf, cwd: &std::path::Path) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

fn setup_source(raw: &str) -> Result<SetupSource, CommandError> {
    match raw {
        "primary-repo" | "primaryRepo" | "primary_repo" | "repo" => Ok(SetupSource::PrimaryRepo),
        "project" => Ok(SetupSource::Project),
        other => Err(invalid(
            "project_setup_source_invalid",
            format!("unknown setup source {other:?}; use primary-repo or project"),
        )),
    }
}

fn mount_scope(raw: &str) -> Result<BindingMountScope, CommandError> {
    match raw {
        "git-root" | "gitRoot" | "git_root" => Ok(BindingMountScope::GitRoot),
        "directory" => Ok(BindingMountScope::Directory),
        other => Err(invalid(
            "project_mount_scope_invalid",
            format!("unknown mount scope {other:?}; use git-root or directory"),
        )),
    }
}

fn repos_of(
    ctx: &BuildContext,
    git: &str,
    dir: &str,
) -> Vec<(Option<String>, PathBuf, Option<BindingMountScope>)> {
    let mut repos: Vec<_> = ctx
        .flags
        .strs(git)
        .iter()
        .map(|raw| {
            let (slug, path) = repo_arg(raw);
            (slug, absolute(path, ctx.session.working_dir()), None)
        })
        .collect();
    repos.extend(ctx.flags.strs(dir).iter().map(|raw| {
        let (slug, path) = repo_arg(raw);
        (
            slug,
            absolute(path, ctx.session.working_dir()),
            Some(BindingMountScope::Directory),
        )
    }));
    repos
}

impl ProjectManageRequest {
    fn from_context(ctx: &BuildContext) -> Result<Self, CommandError> {
        let leaf = ctx.path().last().copied().unwrap_or_default().to_string();
        let project = || ctx.args.require("project");
        Ok(match leaf.as_str() {
            "list" => Self::List,
            "show" => Self::Show {
                project: project()?,
            },
            "create" => Self::Create {
                name: ctx.args.require("name")?,
                repos: repos_of(ctx, "repo", "directory"),
                primary: ctx.flags.string("primary"),
                setup_source: ctx
                    .flags
                    .str("setup-source")
                    .map(setup_source)
                    .transpose()?
                    .unwrap_or_default(),
                default_agent: ctx.flags.string("default-agent"),
            },
            "edit" => Self::Edit {
                project: project()?,
                revision: ctx.flags.string("revision"),
                name: ctx.flags.string("name"),
                add: repos_of(ctx, "add-repo", "add-directory"),
                remove: ctx.flags.strs("remove-repo").to_vec(),
                primary: ctx.flags.string("primary"),
                setup_source: ctx
                    .flags
                    .str("setup-source")
                    .map(setup_source)
                    .transpose()?,
                mount_scope: ctx
                    .flags
                    .strs("mount-scope")
                    .iter()
                    .map(|raw| {
                        let (repo, scope) = raw.split_once('=').ok_or_else(|| {
                            invalid(
                                "project_mount_scope_invalid",
                                format!("--mount-scope takes REPO=git-root|directory, got {raw:?}"),
                            )
                        })?;
                        Ok((repo.to_string(), mount_scope(scope)?))
                    })
                    .collect::<Result<_, CommandError>>()?,
                config: ctx
                    .flags
                    .strs("config-set")
                    .iter()
                    .map(|raw| {
                        let (key, value) = raw.split_once('=').ok_or_else(|| {
                            invalid(
                                "project_config_value_invalid",
                                format!("--config-set takes KEY=VALUE, got {raw:?}"),
                            )
                        })?;
                        Ok(CandidateConfigChange::Set {
                            key: key.trim().to_string(),
                            value: serde_json::Value::String(value.to_string()),
                        })
                    })
                    .chain(ctx.flags.strs("config-unset").iter().map(|key| {
                        Ok(CandidateConfigChange::Unset {
                            key: key.trim().to_string(),
                        })
                    }))
                    .collect::<Result<_, CommandError>>()?,
                dry_run: ctx.flags.bool("dry-run"),
            },
            "approve" => Self::Approve {
                project: project()?,
                revision: ctx.flags.string("revision"),
                yes: ctx.flags.bool("yes"),
            },
            "delete" => Self::Delete {
                project: project()?,
                revision: ctx.flags.string("revision"),
                yes: ctx.flags.bool("yes"),
            },
            other => {
                return Err(invalid(
                    "project_operation_unavailable",
                    format!("`project {other}` is not a project command; use create, list, show, edit, approve or delete; run `awman project --help` for usage"),
                ))
            }
        })
    }

    fn action(&self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Show { .. } => "show",
            Self::Create { .. } => "create",
            Self::Edit { .. } => "edit",
            Self::Approve { .. } => "approve",
            Self::Delete { .. } => "delete",
        }
    }
}

impl ProjectManageCommand {
    pub fn from_context(ctx: &BuildContext) -> Result<Self, CommandError> {
        Ok(Self {
            request: ProjectManageRequest::from_context(ctx)?,
            env: ctx.session.env().clone(),
            git: Arc::clone(&ctx.engines.git_engine),
            runtime: Some(ctx.engines.runtime.clone()),
            local_owner: ctx.project_local_owner,
            cwd: ctx.session.working_dir().to_path_buf(),
        })
    }

    /// A command for an explicit request (tests and other local callers).
    pub fn new(
        request: ProjectManageRequest,
        env: EnvSnapshot,
        git: Arc<GitEngine>,
        local_owner: bool,
        cwd: PathBuf,
    ) -> Self {
        Self {
            request,
            env,
            git,
            runtime: None,
            local_owner,
            cwd,
        }
    }

    pub async fn run_with_frontend<F: CommandFrontend>(
        self,
        _frontend: &mut F,
    ) -> Result<ProjectManageOutcome, CommandError> {
        let action = self.request.action().to_string();
        let view = self.run()?;
        Ok(ProjectManageOutcome {
            action,
            result: serde_json::to_value(&view).unwrap_or(serde_json::Value::Null),
            view: Some(view),
        })
    }

    /// Run the request. Owner-local only: a dispatcher without the local
    /// owner's project authority (a browser, an API-admitted session) is
    /// refused before anything is read.
    pub fn run(&self) -> Result<ProjectManageView, CommandError> {
        if !self.local_owner {
            return Err(invalid(
                "project_binding_unauthorized",
                "`awman project` management commands are for the local owner, on the machine that owns the project",
            ));
        }
        let store = ProjectStore::from_env(&self.env)?;
        let reconciler = self.runtime.as_ref().and_then(|runtime| {
            super::lease_reconcile::LeaseReconciler::new(&self.env, runtime.clone()).ok()
        });
        let mut ops =
            ProjectOperations::new(&store, &self.git, &self.env, BindingAuthorizer::LocalOwner);
        if let Some(reconciler) = reconciler.as_ref() {
            ops = ops.with_reconciler(reconciler);
        }
        let authorizer = BindingAuthorizer::LocalOwner;
        let find = |selector: &str| super::selector::resolve(&store, selector);
        let view = |record: &ProjectRecord| {
            Box::new(
                super::ops::ProjectView {
                    record: record.clone(),
                }
                .to_wire(&authorizer),
            )
        };
        match &self.request {
            ProjectManageRequest::List => Ok(ProjectManageView::List {
                projects: ops.list().to_wire(&authorizer),
            }),
            ProjectManageRequest::Show { project } => {
                let record = find(project)?;
                let review = (record.status != crate::data::project::ProjectStatus::Ready)
                    .then(|| ApprovalReview::new(&ops).review_record(&record))
                    .transpose()
                    .map_err(CommandError::from)?
                    .map(Box::new);
                Ok(ProjectManageView::Show {
                    project: view(&record),
                    project_dir: record.dir.display().to_string(),
                    review,
                })
            }
            ProjectManageRequest::Create {
                name,
                repos,
                primary,
                setup_source,
                default_agent,
            } => {
                let primary = match primary {
                    None => 0,
                    Some(p) => repos
                        .iter()
                        .position(|(slug, path, _)| {
                            slug.as_deref() == Some(p.as_str())
                                || absolute(PathBuf::from(p), &self.cwd) == *path
                        })
                        .ok_or_else(|| {
                            invalid(
                                "project_primary_required",
                                format!(
                                    "--primary {p:?} names none of the --repo/--directory values"
                                ),
                            )
                        })?,
                };
                let draft = ProjectDraft {
                    name: name.clone(),
                    repos: repos
                        .iter()
                        .map(|(slug, path, scope)| RepoDraft {
                            slug: slug.clone(),
                            source: RepoDraftSource::Local { path: path.clone() },
                            mount_scope: *scope,
                        })
                        .collect(),
                    primary,
                    setup_source: *setup_source,
                    default_agent: default_agent.clone(),
                };
                let created = ops.create(&draft).map_err(with_issues)?;
                Ok(ProjectManageView::Created {
                    project: view(&created.record),
                })
            }
            ProjectManageRequest::Edit {
                project, dry_run, ..
            } => {
                let record = find(project)?;
                let editor = ProjectEditor::new(&ops);
                let baseline = editor.baseline_of(&record);
                let candidate = self.edit_candidate(&record, &baseline)?;
                if *dry_run {
                    let preview = editor.preview(record.metadata.id, &candidate)?;
                    return Ok(ProjectManageView::EditPreview { preview });
                }
                let preview = editor.preview(record.metadata.id, &candidate)?;
                if !preview.ok {
                    return Err(issues_error(&preview.issues));
                }
                match editor.save(record.metadata.id, &candidate)? {
                    ProjectBatchSave::Saved { .. } => {
                        let saved = store
                            .find(record.metadata.id)
                            .map_err(ProjectOpError::from)?;
                        Ok(ProjectManageView::Edited {
                            project: view(&saved),
                            preview,
                        })
                    }
                    ProjectBatchSave::Refused { issues, .. } => Err(issues_error(&issues)),
                }
            }
            ProjectManageRequest::Approve {
                project,
                revision,
                yes,
            } => {
                let record = find(project)?;
                let review = ApprovalReview::new(&ops).review_record(&record)?;
                if record.status == crate::data::project::ProjectStatus::Ready {
                    return Err(invalid(
                        "project_already_approved",
                        format!("project {} is already approved", record.metadata.name),
                    ));
                }
                if !yes {
                    return Ok(ProjectManageView::ApprovalReview {
                        name: record.metadata.name.to_string(),
                        review: Box::new(review),
                    });
                }
                // Approve exactly the revision that was reviewed (or named).
                let expected =
                    revision_from_wire(revision.as_deref().unwrap_or(&review.current_revision));
                let approved = ops.approve(record.metadata.id, &expected)?;
                Ok(ProjectManageView::Approved {
                    project: view(&approved.record),
                    review: Box::new(review),
                })
            }
            ProjectManageRequest::Delete {
                project,
                revision,
                yes,
            } => {
                let record = find(project)?;
                let repositories = record
                    .metadata
                    .repos
                    .iter()
                    .map(|r| match &r.source {
                        crate::data::project::BindingSource::Local { root } => {
                            format!("{} ({})", r.slug, root.display())
                        }
                        crate::data::project::BindingSource::Remote { repo_url, .. } => {
                            format!("{} ({repo_url})", r.slug)
                        }
                    })
                    .collect();
                let name = record.metadata.name.to_string();
                let project_dir = record.dir.display().to_string();
                if !yes {
                    return Ok(ProjectManageView::DeletePlan {
                        name,
                        project_dir,
                        revision: record.revision.to_string(),
                        repositories,
                    });
                }
                let expected =
                    revision_from_wire(revision.as_deref().unwrap_or(record.revision.as_str()));
                ops.delete(record.metadata.id, &expected)?;
                Ok(ProjectManageView::Deleted {
                    name,
                    project_dir,
                    repositories,
                })
            }
        }
    }

    /// The whole candidate for `project edit`: the baseline plus the flags.
    fn edit_candidate(
        &self,
        record: &ProjectRecord,
        baseline: &crate::data::project::ProjectEditorBaseline,
    ) -> Result<crate::data::project::ProjectEditorCandidate, CommandError> {
        let ProjectManageRequest::Edit {
            revision,
            name,
            add,
            remove,
            primary,
            setup_source,
            mount_scope,
            config,
            ..
        } = &self.request
        else {
            unreachable!("edit_candidate is only called for `project edit`");
        };
        let mut candidate = candidate_from_baseline(baseline);
        if let Some(revision) = revision {
            candidate.opening_revision = revision.trim().to_ascii_lowercase();
        }
        if let Some(name) = name {
            candidate.metadata.name = name.clone();
        }
        if let Some(source) = setup_source {
            candidate.metadata.setup_source = *source;
        }
        let binding_of = |selector: &str| {
            record
                .metadata
                .repos
                .iter()
                .find(|r| {
                    r.slug.as_str().eq_ignore_ascii_case(selector) || r.id.to_string() == selector
                })
                .map(|r| r.id)
                .ok_or_else(|| {
                    invalid(
                        "project_binding_unavailable",
                        format!(
                            "project {} has no repository {selector:?}; run `awman project show {}` and use one of its listed repository slugs or IDs",
                            record.metadata.name,
                            super::actions::shell_quote(record.metadata.name.as_str())
                        ),
                    )
                })
        };
        for selector in remove {
            let id = binding_of(selector)?;
            candidate
                .metadata
                .repos
                .retain(|r| !matches!(r, CandidateRepo::Existing { id: kept, .. } if *kept == id));
        }
        for (selector, scope) in mount_scope {
            let id = binding_of(selector)?;
            for repo in &mut candidate.metadata.repos {
                if let CandidateRepo::Existing {
                    id: kept,
                    mount_scope,
                } = repo
                {
                    if *kept == id {
                        *mount_scope = Some(*scope);
                    }
                }
            }
        }
        for (slug, path, scope) in add {
            candidate.metadata.repos.push(CandidateRepo::New {
                repo: RepoDraftWire {
                    slug: slug.clone(),
                    source: RepoDraftSourceWire::Local { path: path.clone() },
                    mount_scope: *scope,
                },
            });
        }
        if let Some(selector) = primary {
            candidate.metadata.primary = match binding_of(selector) {
                Ok(id) => CandidatePrimary::Existing(id),
                Err(e) => {
                    // A repository this edit adds, named by slug or path.
                    let index = candidate.metadata.repos.iter().position(|r| match r {
                        CandidateRepo::New { repo } => {
                            repo.slug.as_deref() == Some(selector.as_str())
                                || matches!(&repo.source, RepoDraftSourceWire::Local { path }
                                    if *path == absolute(PathBuf::from(selector), &self.cwd))
                        }
                        CandidateRepo::Existing { .. } => false,
                    });
                    CandidatePrimary::Index(index.ok_or(e)?)
                }
            };
        }
        candidate.config = config.clone();
        Ok(candidate)
    }
}

/// A validation failure with every issue in the message.
fn with_issues(e: ProjectOpError) -> CommandError {
    if e.issues.is_empty() {
        return e.into();
    }
    let details: Vec<String> = e
        .issues
        .iter()
        .map(|i| format!("  - {}", i.message))
        .collect();
    invalid(e.code, format!("{}\n{}", e.message, details.join("\n")))
}

fn issues_error(issues: &[ProjectEditorIssue]) -> CommandError {
    let code = issues
        .first()
        .and_then(|i| PROJECT_CODES.iter().find(|c| **c == i.code))
        .copied()
        .unwrap_or("project_invalid");
    let lines: Vec<String> = issues
        .iter()
        .map(|i| format!("  - {}", i.message))
        .collect();
    invalid(code, format!("nothing was saved:\n{}", lines.join("\n")))
}

/// Every code a project editor issue can carry, so a refusal keeps its own
/// code when it becomes a [`CommandError`]. Editor issues reach this module
/// as wire strings; the test below keeps the list complete.
const PROJECT_CODES: &[&str] = &[
    "project_already_approved",
    "project_binding_duplicate",
    "project_binding_id_duplicate",
    "project_binding_overlap",
    "project_binding_submodule",
    "project_binding_unauthorized",
    "project_binding_unavailable",
    "project_config_invalid",
    "project_config_key_invalid",
    "project_config_metadata",
    "project_config_scope",
    "project_config_value_invalid",
    "project_default_agent_invalid",
    "project_default_agent_scope",
    "project_dir_conflict",
    "project_dir_name_invalid",
    "project_duplicate_id",
    "project_in_use",
    "project_integrity",
    "project_invalid",
    "project_io",
    "project_malformed",
    "project_mount_scope_invalid",
    "project_mount_scope_required",
    "project_name_conflict",
    "project_name_control_character",
    "project_name_empty",
    "project_name_invalid",
    "project_name_reserved",
    "project_name_too_long",
    "project_needs_approval",
    "project_no_bindings",
    "project_not_found",
    "project_observer_forbidden",
    "project_operation_unavailable",
    "project_owner_only",
    "project_primary_not_in_project",
    "project_primary_required",
    "project_remote_mismatch",
    "project_remote_url_invalid",
    "project_repo_config_invalid",
    "project_revision_conflict",
    "project_root_not_absolute",
    "project_schema_unsupported",
    "project_setup_source_invalid",
    "project_slug_conflict",
    "project_slug_duplicate",
    "project_slug_invalid",
    "project_symlink_escape",
    "project_unavailable",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_arguments_take_an_optional_slug() {
        assert_eq!(
            repo_arg("app=/work/app"),
            (Some("app".into()), "/work/app".into())
        );
        assert_eq!(repo_arg("/work/a=b"), (None, "/work/a=b".into()));
        assert_eq!(repo_arg("/work/app"), (None, "/work/app".into()));
    }

    /// Every `project_*` code the editor's issue sources can emit keeps its
    /// own code instead of collapsing to `project_invalid`.
    #[test]
    fn every_emitted_project_code_is_known() {
        let sources = [
            include_str!("editor.rs"),
            include_str!("ops.rs"),
            include_str!("session.rs"),
            include_str!("../commands/config.rs"),
            include_str!("../commands/mount_scope.rs"),
            include_str!("../../data/project/metadata.rs"),
            include_str!("../../data/project/store.rs"),
        ];
        for source in sources {
            for literal in source.split("\"project_").skip(1) {
                let Some(end) = literal.find('"') else {
                    continue;
                };
                let rest = &literal[..end];
                if rest.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                    let code = format!("project_{rest}");
                    assert!(PROJECT_CODES.contains(&code.as_str()), "{code}");
                }
            }
        }
    }

    #[test]
    fn editor_issue_codes_stay_stable() {
        let issues = vec![ProjectEditorIssue {
            code: "project_revision_conflict".into(),
            field: crate::data::project::ProjectEditorField::Revision,
            message: "changed".into(),
        }];
        let CommandError::Project(data) = issues_error(&issues) else {
            panic!("a project error");
        };
        assert_eq!(data.code, "project_revision_conflict");
        assert!(data.message.contains("nothing was saved"));
    }
}
