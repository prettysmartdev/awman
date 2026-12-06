//! Typed project operations shared by the CLI, TUI, web and HTTP API
//! (WI 0045 §11.1). Validation reports every problem at once, creation is
//! all-or-nothing, and every mutation is revision-checked and re-authorizes
//! the complete resulting binding set before it is approved.
use crate::{
    command::{
        commands::mount_scope::MountScope,
        error::CommandError,
        project::session::{
            authorize_root, is_protected, overlap_problems, BindingAuthorizer,
            ProjectSessionBinder, RootCheck,
        },
    },
    data::{
        config::env::EnvSnapshot,
        error::DataError,
        frontend_protocol::{
            ProjectDraftWire, ProjectEditWire, ProjectFieldWire, ProjectIssueWire, ProjectListWire,
            ProjectPreviewWire, ProjectResult, ProjectValidationWire, ProjectViewWire,
            RepoDraftSourceWire, RepoDraftWire, RepoPreviewWire,
        },
        instance_snapshot::{MalformedProjectView, ProjectEntryStatus, ProjectRepoView},
        project::{
            approval::{AuthorizedProjectAccess, ProjectAction},
            paths::repo_guest_path,
            *,
        },
        session::GitRootResolver,
    },
    engine::git::GitEngine,
};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct ProjectDraft {
    pub name: String,
    pub repos: Vec<RepoDraft>,
    /// Index into `repos` of the default primary.
    pub primary: usize,
    pub setup_source: SetupSource,
    pub default_agent: Option<String>,
}
#[derive(Debug)]
pub struct RepoDraft {
    pub slug: Option<String>,
    pub source: RepoDraftSource,
    pub mount_scope: Option<BindingMountScope>,
}
#[derive(Debug)]
pub enum RepoDraftSource {
    Local {
        path: PathBuf,
    },
    Remote {
        repo_url: String,
        branch: Option<String>,
    },
}
#[derive(Debug)]
pub struct ProjectValidation {
    pub ok: bool,
    pub issues: Vec<ProjectIssue>,
    pub preview: Option<ProjectPreview>,
}
#[derive(Debug)]
pub struct ProjectIssue {
    pub code: String,
    pub field: ProjectField,
    pub message: String,
}
#[derive(Debug)]
pub enum ProjectField {
    Name,
    Repo(usize),
    Slug(usize),
    Primary,
    SetupSource,
    DefaultAgent,
    General,
}
#[derive(Debug)]
pub struct RepoPreview {
    pub slug: String,
    pub root: String,
    pub mount_scope: BindingMountScope,
    pub guest_path: String,
    pub is_git: bool,
    pub is_primary: bool,
}
#[derive(Debug)]
pub struct ProjectPreview {
    pub dir_name: String,
    pub project_dir: String,
    pub repos: Vec<RepoPreview>,
    pub setup_source: SetupSource,
    pub setup_origin: String,
    pub requirements: SetupRequirements,
    pub offer_project_setup: bool,
    pub offer_refresh_audit: bool,
}
#[derive(Debug, Clone)]
pub struct ProjectView {
    pub record: ProjectRecord,
}
#[derive(Debug)]
pub struct ProjectList {
    pub projects: Vec<ProjectView>,
    pub malformed: Vec<MalformedProject>,
}
#[derive(Debug)]
pub enum ProjectEdit {
    Rename { name: String },
    AddRepo { repo: RepoDraft },
    RemoveRepo { repo: RepoBindingId },
    SetPrimary { repo: RepoBindingId },
    SetSetupSource { source: SetupSource },
}
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProjectOpError {
    pub code: &'static str,
    pub message: String,
    pub issues: Vec<ProjectIssue>,
}

// ─── Error mapping ──────────────────────────────────────────────────────────

impl ProjectOpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            issues: vec![],
        }
    }
    pub fn observer() -> Self {
        Self::new(
            "project_observer_forbidden",
            "read-only observers cannot create, edit or select projects or open sessions in them; ask the local owner to make the change",
        )
    }
    /// An API-key frontend is never the local owner (WI 0045 §11.2).
    pub fn api_key_forbidden() -> Self {
        Self::new(
            "project_binding_unauthorized",
            "an API-key frontend cannot create, edit, approve, delete or select projects or open sessions in them; ask the local owner to make the change on the machine that owns the project",
        )
    }
    pub fn to_result(&self) -> ProjectResult {
        ProjectResult::Error {
            code: self.code.into(),
            message: self.message.clone(),
            issues: self.issues.iter().map(ProjectIssue::to_wire).collect(),
        }
    }
    /// The HTTP status for this error (§11.5).
    pub fn http_status(&self) -> u16 {
        match self.code {
            "project_not_found" => 404,
            "project_name_conflict"
            | "project_dir_conflict"
            | "project_revision_conflict"
            | "project_needs_approval"
            | "project_in_use" => 409,
            "project_binding_unauthorized" | "project_observer_forbidden" => 403,
            _ => 422,
        }
    }
}
impl From<ProjectStoreError> for ProjectOpError {
    fn from(e: ProjectStoreError) -> Self {
        Self::new(e.code(), e.to_string())
    }
}
impl From<CommandError> for ProjectOpError {
    fn from(e: CommandError) -> Self {
        Self::new(e.code(), e.to_string())
    }
}
impl From<ProjectOpError> for CommandError {
    fn from(e: ProjectOpError) -> Self {
        CommandError::Project(crate::command::error::ProjectOpErrorData {
            code: e.code,
            message: e.message,
        })
    }
}

// ─── Wire conversions ───────────────────────────────────────────────────────

impl From<RepoDraftWire> for RepoDraft {
    fn from(w: RepoDraftWire) -> Self {
        Self {
            slug: w.slug,
            source: match w.source {
                RepoDraftSourceWire::Local { path } => RepoDraftSource::Local { path },
                RepoDraftSourceWire::Remote { repo_url, branch } => {
                    RepoDraftSource::Remote { repo_url, branch }
                }
            },
            mount_scope: w.mount_scope,
        }
    }
}
impl From<ProjectDraftWire> for ProjectDraft {
    fn from(w: ProjectDraftWire) -> Self {
        Self {
            name: w.name,
            repos: w.repos.into_iter().map(Into::into).collect(),
            primary: w.primary,
            setup_source: w.setup_source,
            default_agent: w.default_agent,
        }
    }
}
impl From<ProjectEditWire> for ProjectEdit {
    fn from(w: ProjectEditWire) -> Self {
        match w {
            ProjectEditWire::Rename { name } => Self::Rename { name },
            ProjectEditWire::AddRepo { repo } => Self::AddRepo { repo: repo.into() },
            ProjectEditWire::RemoveRepo { repo } => Self::RemoveRepo { repo },
            ProjectEditWire::SetPrimary { repo } => Self::SetPrimary { repo },
            ProjectEditWire::SetSetupSource { source } => Self::SetSetupSource { source },
        }
    }
}
impl ProjectField {
    fn to_wire(&self) -> ProjectFieldWire {
        match self {
            Self::Name => ProjectFieldWire::Name,
            Self::Repo(i) => ProjectFieldWire::Repo(*i),
            Self::Slug(i) => ProjectFieldWire::Slug(*i),
            Self::Primary => ProjectFieldWire::Primary,
            Self::SetupSource => ProjectFieldWire::SetupSource,
            Self::DefaultAgent => ProjectFieldWire::DefaultAgent,
            Self::General => ProjectFieldWire::General,
        }
    }
}
impl ProjectIssue {
    fn new(code: impl Into<String>, field: ProjectField, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            field,
            message: message.into(),
        }
    }
    pub fn to_wire(&self) -> ProjectIssueWire {
        ProjectIssueWire {
            code: self.code.clone(),
            field: self.field.to_wire(),
            message: self.message.clone(),
        }
    }
}
impl ProjectValidation {
    pub fn to_wire(&self) -> ProjectValidationWire {
        ProjectValidationWire {
            ok: self.ok,
            issues: self.issues.iter().map(ProjectIssue::to_wire).collect(),
            preview: self.preview.as_ref().map(|p| ProjectPreviewWire {
                dir_name: p.dir_name.clone(),
                project_dir: p.project_dir.clone(),
                repos: p
                    .repos
                    .iter()
                    .map(|r| RepoPreviewWire {
                        slug: r.slug.clone(),
                        root: r.root.clone(),
                        mount_scope: r.mount_scope,
                        guest_path: r.guest_path.clone(),
                        is_git: r.is_git,
                        is_primary: r.is_primary,
                    })
                    .collect(),
                setup_source: p.setup_source,
                setup_origin: p.setup_origin.clone(),
                requirements: p.requirements.clone(),
                offer_project_setup: p.offer_project_setup,
                offer_refresh_audit: p.offer_refresh_audit,
            }),
        }
    }
}

/// Redacted display of a host path the caller may not see.
pub const HIDDEN_PATH: &str = "(outside your authorized directories)";

/// Entry status as frontends render it.
pub fn entry_status(record: &ProjectRecord) -> ProjectEntryStatus {
    match record.status {
        ProjectStatus::Ready => ProjectEntryStatus::Ready,
        ProjectStatus::NeedsApproval => ProjectEntryStatus::NeedsApproval,
    }
}

/// Repo rows of a record; paths the caller may not see are redacted.
pub fn repo_views(
    record: &ProjectRecord,
    authorizer: &BindingAuthorizer<'_>,
) -> Vec<ProjectRepoView> {
    record
        .metadata
        .repos
        .iter()
        .map(|r| {
            let (root_display, available) = match &r.source {
                BindingSource::Local { root } => (
                    if authorizer.may_see(root) {
                        root.display().to_string()
                    } else {
                        HIDDEN_PATH.into()
                    },
                    // Never probe a path the caller may not see.
                    authorizer.may_see(root) && root.is_dir(),
                ),
                BindingSource::Remote { repo_url, .. } => (repo_url.clone(), false),
            };
            ProjectRepoView {
                id: r.id,
                slug: r.slug.to_string(),
                root_display,
                mount_scope: r.mount_scope,
                guest_path: repo_guest_path(&r.slug).display().to_string(),
                is_primary: r.id == record.metadata.primary_repo_id,
                available,
            }
        })
        .collect()
}

impl ProjectView {
    pub fn to_wire(&self, authorizer: &BindingAuthorizer<'_>) -> ProjectViewWire {
        let r = &self.record;
        ProjectViewWire {
            id: r.metadata.id,
            name: r.metadata.name.to_string(),
            dir_name: r.dir_name.to_string(),
            // The awman home location is the local owner's alone (M6).
            project_dir: if authorizer.is_local_owner() {
                r.dir.display().to_string()
            } else {
                HIDDEN_PATH.into()
            },
            status: entry_status(r),
            revision: r.revision.to_string(),
            setup_source: r.metadata.setup_source,
            primary_repo_id: r.metadata.primary_repo_id,
            repos: repo_views(r, authorizer),
        }
    }
}
pub fn malformed_view(m: &MalformedProject) -> MalformedProjectView {
    MalformedProjectView {
        dir_name: m.dir_name.clone(),
        code: m.error.code().into(),
        message: m.error.to_string(),
    }
}
impl ProjectList {
    pub fn to_wire(&self, authorizer: &BindingAuthorizer<'_>) -> ProjectListWire {
        ProjectListWire {
            projects: self
                .projects
                .iter()
                .map(|p| p.to_wire(authorizer))
                .collect(),
            // Malformed entries carry raw errors with host paths.
            malformed: if authorizer.is_local_owner() {
                self.malformed.iter().map(malformed_view).collect()
            } else {
                Vec::new()
            },
        }
    }
}

// ─── Operations ─────────────────────────────────────────────────────────────

/// One resolved draft binding.
pub(crate) struct ResolvedRepo {
    pub(crate) slug: RepoSlug,
    pub(crate) root: PathBuf,
    pub(crate) mount_scope: BindingMountScope,
    pub(crate) is_git: bool,
}

pub struct ProjectOperations<'a> {
    store: &'a ProjectStore,
    git: &'a GitEngine,
    env: &'a EnvSnapshot,
    authorizer: BindingAuthorizer<'a>,
    /// A read-only observer frontend (WI 0118): it reads filtered state and
    /// mutates nothing, whatever its binding authority.
    observer: bool,
    /// Crash-lease reconciliation run before a mutation or deletion takes
    /// its lease (WI 0118, M3b). `None` reconciles nothing, so an existing
    /// marker keeps blocking exactly as before.
    reconciler: Option<&'a dyn crate::command::project::lease_reconcile::ProjectUseReconciler>,
}

pub(crate) fn not_local_owner(action: &str) -> ProjectOpError {
    ProjectOpError::new(
        "project_binding_unauthorized",
        format!("only the local owner can {action} a project; ask the local owner to make this change on the machine that owns the project"),
    )
}

impl<'a> ProjectOperations<'a> {
    pub fn new(
        store: &'a ProjectStore,
        git: &'a GitEngine,
        env: &'a EnvSnapshot,
        authorizer: BindingAuthorizer<'a>,
    ) -> Self {
        Self {
            store,
            git,
            env,
            authorizer,
            observer: false,
            reconciler: None,
        }
    }
    /// Mark the caller as a read-only observer (WI 0118).
    pub fn as_observer(mut self, observer: bool) -> Self {
        self.observer = observer;
        self
    }
    /// Run `reconciler` before `edit`, `approve`, `delete` and an editor save
    /// take their mutation or delete lease (WI 0118 lease seam).
    pub fn with_reconciler(
        mut self,
        reconciler: &'a dyn crate::command::project::lease_reconcile::ProjectUseReconciler,
    ) -> Self {
        self.reconciler = Some(reconciler);
        self
    }
    pub fn authorizer(&self) -> &BindingAuthorizer<'a> {
        &self.authorizer
    }
    pub fn store(&self) -> &ProjectStore {
        self.store
    }
    pub fn env(&self) -> &EnvSnapshot {
        self.env
    }
    pub fn git(&self) -> &GitEngine {
        self.git
    }
    pub fn is_observer(&self) -> bool {
        self.observer
    }
    /// Who is asking, for the action projection and owner-only checks.
    pub fn caller(&self) -> crate::command::project::actions::ActionCaller {
        use crate::command::project::actions::ActionCaller;
        if self.observer {
            return ActionCaller::Observer;
        }
        match &self.authorizer {
            BindingAuthorizer::LocalOwner => ActionCaller::LocalOwner,
            BindingAuthorizer::LaunchContext { .. } => ActionCaller::Browser,
            BindingAuthorizer::ApiPolicy { .. } | BindingAuthorizer::Pinned { .. } => {
                ActionCaller::ApiKey
            }
        }
    }
    /// Reconcile crashed uses of `id` before a mutation takes its lease.
    /// Whatever stays unreconciled keeps blocking through the lease store.
    pub(crate) fn reconcile_before_mutation(
        &self,
        id: ProjectId,
    ) -> crate::data::project::reconcile::ReconcileReport {
        // An observer mutates nothing, lease markers included. Recovery is an
        // owner-local lifecycle action: a browser or API-key caller never
        // triggers marker removal or runtime inspection (the markers keep
        // blocking and the owner shell recovers them).
        if self.observer || !self.authorizer.is_local_owner() {
            return Default::default();
        }
        if let Some(reconciler) = self.reconciler {
            let report = reconciler.reconcile(id);
            if report.has_unreconciled() {
                tracing::info!(project = %id, "project has unreconciled lifecycle uses");
            }
            return report;
        }
        Default::default()
    }
    pub(crate) fn refuse_observer(&self) -> Result<(), ProjectOpError> {
        if self.observer {
            return Err(ProjectOpError::observer());
        }
        Ok(())
    }
    pub(crate) fn binder(&self) -> ProjectSessionBinder<'_> {
        ProjectSessionBinder::new(self.store, self.git).with_env(self.env)
    }

    /// Every discovered project plus isolated malformed entries. Never writes.
    /// A caller other than the local owner sees only projects whose every
    /// local binding it may see (security review M6).
    pub fn list(&self) -> ProjectList {
        let discovery = self.store.discover();
        let mut projects: Vec<_> = discovery
            .projects
            .into_iter()
            .filter(|record| self.visible(record))
            .map(|record| ProjectView { record })
            .collect();
        projects.sort_by(|a, b| {
            a.record
                .metadata
                .name
                .collation_key()
                .cmp(&b.record.metadata.name.collation_key())
        });
        ProjectList {
            projects,
            malformed: discovery.malformed,
        }
    }
    pub fn show(&self, id: ProjectId) -> Result<ProjectView, ProjectOpError> {
        let record = self.store.find(id)?;
        if !self.visible(&record) {
            return Err(crate::data::project::ProjectStoreError::NotFound(id.to_string()).into());
        }
        Ok(ProjectView { record })
    }
    pub(crate) fn visible(&self, record: &ProjectRecord) -> bool {
        self.authorizer.is_local_owner()
            || record.metadata.repos.iter().all(|r| match &r.source {
                BindingSource::Local { root } => self.authorizer.may_see(root),
                BindingSource::Remote { .. } => true,
            })
    }

    /// Resolve one draft binding: canonical root, mount scope, Git status
    /// and the caller's authorization. Problems become issues.
    fn resolve_repo(
        &self,
        index: usize,
        repo: &RepoDraft,
        issues: &mut Vec<ProjectIssue>,
    ) -> Option<(PathBuf, BindingMountScope, bool)> {
        let path = match &repo.source {
            RepoDraftSource::Local { path } => path,
            RepoDraftSource::Remote { repo_url, .. } => {
                issues.push(ProjectIssue::new(
                    "project_binding_unavailable",
                    ProjectField::Repo(index),
                    format!(
                        "{repo_url}: remote bindings need clone provisioning on this daemon, which is not available; bind a local checkout"
                    ),
                ));
                return None;
            }
        };
        if !path.is_absolute() {
            issues.push(ProjectIssue::new(
                "project_root_not_absolute",
                ProjectField::Repo(index),
                format!("{} is not an absolute path; enter the full path to an existing repository or working directory on this machine", path.display()),
            ));
            return None;
        }
        // Security review M6: a caller other than the local owner is refused
        // before the path is canonicalized, stat'ed or searched for a Git
        // root, with one generic message, so validation cannot map the host
        // filesystem outside its authorized directories.
        if !self.authorizer.is_local_owner()
            && (path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
                || !self.authorizer.may_see(path))
        {
            issues.push(ProjectIssue::new(
                "project_binding_unauthorized",
                ProjectField::Repo(index),
                format!("repo {} is outside the directories you may bind; choose a directory within your authorized workspace or ask the local owner to configure the project", index + 1),
            ));
            return None;
        }
        let canonical = match path.canonicalize() {
            Ok(p) if p.is_dir() => p,
            Ok(p) => {
                issues.push(ProjectIssue::new(
                    "project_binding_unavailable",
                    ProjectField::Repo(index),
                    format!("{} is not a directory; choose the checkout or working directory itself, not a file", p.display()),
                ));
                return None;
            }
            Err(e) => {
                issues.push(ProjectIssue::new(
                    "project_binding_unavailable",
                    ProjectField::Repo(index),
                    format!("cannot open {}: {e}; check that the directory exists on this machine and is accessible to your account, then enter its full path again", path.display()),
                ));
                return None;
            }
        };
        let git_root = GitRootResolver::resolve(self.git, &canonical)
            .ok()
            .and_then(|r| r.canonicalize().ok());
        let (root, scope) =
            match MountScope::resolve_binding(&canonical, git_root.as_deref(), repo.mount_scope) {
                Ok(v) => v,
                Err(e) => {
                    issues.push(ProjectIssue::new(
                        e.code(),
                        ProjectField::Repo(index),
                        e.to_string(),
                    ));
                    return None;
                }
            };
        if is_protected(&root, self.store, Some(self.env)) {
            issues.push(ProjectIssue::new(
                "project_binding_unauthorized",
                ProjectField::Repo(index),
                format!(
                    "{} is a protected awman or credential location; choose a repository or working directory outside awman's data and credential folders",
                    root.display()
                ),
            ));
            return None;
        }
        if let Err(e) = authorize_root(&format!("repo {}", index + 1), &root, &self.authorizer) {
            issues.push(ProjectIssue::new(
                e.code(),
                ProjectField::Repo(index),
                e.to_string(),
            ));
            return None;
        }
        let is_git = git_root.as_deref() == Some(root.as_path());
        Some((root, scope, is_git))
    }

    /// Resolve all drafts, assign unique slugs and check overlaps against
    /// each other and `existing` bindings.
    pub(crate) fn resolve_repos(
        &self,
        drafts: &[RepoDraft],
        existing: &[RepoBinding],
        index_offset: usize,
        issues: &mut Vec<ProjectIssue>,
    ) -> Vec<Option<ResolvedRepo>> {
        let mut taken: Vec<RepoSlug> = existing.iter().map(|r| r.slug.clone()).collect();
        // Explicit slugs first, so suggestions avoid them.
        let explicit: Vec<Option<RepoSlug>> = drafts
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let raw = d.slug.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
                match RepoSlug::parse(raw) {
                    Ok(slug) => Some(slug),
                    Err(e) => {
                        issues.push(ProjectIssue::new(
                            "project_slug_invalid",
                            ProjectField::Slug(i + index_offset),
                            e.to_string(),
                        ));
                        None
                    }
                }
            })
            .collect();
        for (i, slug) in explicit.iter().enumerate() {
            if let Some(slug) = slug {
                if taken
                    .iter()
                    .any(|t| t.as_str().eq_ignore_ascii_case(slug.as_str()))
                {
                    issues.push(ProjectIssue::new(
                        "project_slug_conflict",
                        ProjectField::Slug(i + index_offset),
                        format!("slug {slug} is already used in this project; enter a different slug for this repository (ignoring case)"),
                    ));
                } else {
                    taken.push(slug.clone());
                }
            }
        }
        let mut resolved = Vec::with_capacity(drafts.len());
        for (i, draft) in drafts.iter().enumerate() {
            let index = i + index_offset;
            let Some((root, mount_scope, is_git)) = self.resolve_repo(index, draft, issues) else {
                resolved.push(None);
                continue;
            };
            let slug = match &explicit[i] {
                Some(slug) => slug.clone(),
                None if draft.slug.as_deref().is_some_and(|s| !s.trim().is_empty()) => {
                    resolved.push(None);
                    continue;
                }
                None => {
                    let slug = RepoSlug::suggest(&root.to_string_lossy(), &taken);
                    taken.push(slug.clone());
                    slug
                }
            };
            resolved.push(Some(ResolvedRepo {
                slug,
                root,
                mount_scope,
                is_git,
            }));
        }
        let mut checks: Vec<(Option<usize>, RootCheck<'_>)> = existing
            .iter()
            .filter_map(|r| match &r.source {
                BindingSource::Local { root } => Some((
                    None,
                    RootCheck {
                        slug: r.slug.as_str(),
                        root: root.as_path(),
                    },
                )),
                BindingSource::Remote { .. } => None,
            })
            .collect();
        for (i, r) in resolved.iter().enumerate() {
            if let Some(r) = r {
                checks.push((
                    Some(i + index_offset),
                    RootCheck {
                        slug: r.slug.as_str(),
                        root: &r.root,
                    },
                ));
            }
        }
        let (indices, roots): (Vec<_>, Vec<_>) = checks.into_iter().unzip();
        for (j, code, message) in overlap_problems(&roots) {
            let field = indices[j].map_or(ProjectField::General, ProjectField::Repo);
            issues.push(ProjectIssue::new(code, field, message));
        }
        resolved
    }

    /// Full validation without saving (§11.1).
    pub fn validate(&self, draft: &ProjectDraft) -> ProjectValidation {
        let mut issues = vec![];
        if let Some(agent) = draft.default_agent.as_deref() {
            if draft.setup_source != SetupSource::Project {
                issues.push(ProjectIssue::new(
                    "project_default_agent_scope",
                    ProjectField::DefaultAgent,
                    "a project default agent requires project-owned setup; pass `--setup-source project` to `awman project create` or `awman project edit`, or clear the default agent",
                ));
            } else if let Err(error) = crate::data::session::AgentName::new(agent) {
                issues.push(ProjectIssue::new(
                    "project_default_agent_invalid",
                    ProjectField::DefaultAgent,
                    format!("{error}; enter a valid agent name or leave the default agent blank"),
                ));
            }
        }
        let discovery = self.store.discover();
        let name = match ProjectName::parse(&draft.name) {
            Ok(name) => {
                if discovery
                    .projects
                    .iter()
                    .any(|p| p.metadata.name.collation_key() == name.collation_key())
                {
                    issues.push(ProjectIssue::new(
                        "project_name_conflict",
                        ProjectField::Name,
                        format!("a project named {name} already exists; choose a different name or open the existing project"),
                    ));
                }
                Some(name)
            }
            Err(e) => {
                issues.push(ProjectIssue::new(
                    "project_name_invalid",
                    ProjectField::Name,
                    e.to_string(),
                ));
                None
            }
        };
        if draft.repos.is_empty() {
            issues.push(ProjectIssue::new(
                "project_no_bindings",
                ProjectField::General,
                "add at least one repository or working directory",
            ));
        } else if draft.primary >= draft.repos.len() {
            issues.push(ProjectIssue::new(
                "project_primary_required",
                ProjectField::Primary,
                "choose one of the project's repositories as the default primary",
            ));
        }
        let resolved = self.resolve_repos(&draft.repos, &[], 0, &mut issues);
        // Every bound repository contributes narrowing policies even when the
        // project owns ordinary setup. Catch an unreadable or invalid config
        // before creation, instead of saving a project whose first tab fails.
        for (index, repo) in resolved.iter().enumerate() {
            let Some(repo) = repo else {
                continue;
            };
            let path = crate::data::config::file::repo_config_path(&repo.root);
            let result = crate::data::fs::config_file::read_config_file_within(&repo.root, &path)
                .and_then(|text| match text {
                    Some(text) => crate::data::config::ConfigFile::parse(
                        &text,
                        crate::data::config::file::FileKind::Repo,
                        &path,
                    )
                    .map(|_| ()),
                    None => Ok(()),
                });
            if let Err(error) = result {
                issues.push(ProjectIssue::new(
                    "project_repo_config_invalid",
                    ProjectField::Repo(index),
                    format!("{error}; repair the repository configuration at {} or restore a valid backup, then validate the project again", path.display()),
                ));
            }
        }
        let preview = name.and_then(|name| {
            let primary = resolved.get(draft.primary)?.as_ref()?;
            let existing: Vec<ProjectDirName> = std::fs::read_dir(self.store.projects_dir())
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .filter_map(|e| {
                            ProjectDirName::parse(
                                &e.file_name().to_string_lossy().to_ascii_lowercase(),
                            )
                            .ok()
                        })
                        .collect()
                })
                .unwrap_or_default();
            let dir_name = ProjectDirName::derive(&name, ProjectId::new(), &existing);
            let project_dir = self.store.project_dir(&dir_name);
            Some(self.preview(draft, &resolved, primary, &dir_name, &project_dir))
        });
        ProjectValidation {
            ok: issues.is_empty() && preview.is_some(),
            issues,
            preview,
        }
    }

    fn preview(
        &self,
        draft: &ProjectDraft,
        resolved: &[Option<ResolvedRepo>],
        primary: &ResolvedRepo,
        dir_name: &ProjectDirName,
        project_dir: &Path,
    ) -> ProjectPreview {
        use crate::command::project::setup::inspect_setup_requirements;
        let primary_requirements =
            inspect_setup_requirements(SetupSource::PrimaryRepo, Some(&primary.root), None, &[]);
        let requirements = match draft.setup_source {
            SetupSource::PrimaryRepo => primary_requirements.clone(),
            SetupSource::Project => inspect_setup_requirements(
                SetupSource::Project,
                Some(&primary.root),
                Some(project_dir),
                &[],
            ),
        };
        ProjectPreview {
            dir_name: dir_name.to_string(),
            project_dir: project_dir.display().to_string(),
            repos: resolved
                .iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    let r = r.as_ref()?;
                    Some(RepoPreview {
                        slug: r.slug.to_string(),
                        root: r.root.display().to_string(),
                        mount_scope: r.mount_scope,
                        guest_path: repo_guest_path(&r.slug).display().to_string(),
                        is_git: r.is_git,
                        is_primary: i == draft.primary,
                    })
                })
                .collect(),
            setup_source: draft.setup_source,
            setup_origin: match draft.setup_source {
                SetupSource::PrimaryRepo => primary.root.display().to_string(),
                SetupSource::Project => project_dir.display().to_string(),
            },
            offer_project_setup: draft.setup_source == SetupSource::PrimaryRepo
                && !primary_requirements.is_complete(),
            offer_refresh_audit: draft.setup_source == SetupSource::Project,
            requirements,
        }
    }

    /// Authorize the complete record for this caller and record approval.
    fn approve_record(&self, record: &ProjectRecord) -> Result<ProjectRecord, ProjectOpError> {
        self.binder()
            .authorize_bindings(&record.metadata, &self.authorizer)?;
        let access = AuthorizedProjectAccess::checked(
            record,
            self.authorizer.principal().into(),
            ProjectAction::Approve,
        )
        .map_err(|e| ProjectOpError::new("project_unavailable", e.to_string()))?;
        Ok(self.store.approve_authorized(&access)?)
    }

    /// validate → stage (project-owned setup scaffolded in the same stage)
    /// → commit → authorize and approve. Any failure leaves no project.
    pub fn create(&self, draft: &ProjectDraft) -> Result<ProjectView, ProjectOpError> {
        self.refuse_observer()?;
        let validation = self.validate(draft);
        if !validation.ok {
            let code = validation
                .issues
                .first()
                .map(|i| static_code(&i.code))
                .unwrap_or("project_invalid");
            return Err(ProjectOpError {
                code,
                message: validation
                    .issues
                    .first()
                    .map(|i| i.message.clone())
                    .unwrap_or_else(|| "the project draft is incomplete; provide a name, at least one repository, a primary repository and a setup source, then check again".into()),
                issues: validation.issues,
            });
        }
        self.store.prepare_create()?;
        let mut scratch = vec![];
        let resolved = self.resolve_repos(&draft.repos, &[], 0, &mut scratch);
        // A binding that changed between validation and this second pass is
        // an unavailable binding, never a panic (security review L18).
        let repos: Vec<RepoBinding> = resolved
            .into_iter()
            .map(|r| {
                r.map(|r| RepoBinding {
                    id: RepoBindingId::new(),
                    slug: r.slug,
                    source: BindingSource::Local { root: r.root },
                    mount_scope: r.mount_scope,
                })
                .ok_or_else(|| {
                    ProjectOpError::new(
                        "project_binding_unavailable",
                        scratch
                            .first()
                            .map(|i| i.message.clone())
                            .unwrap_or_else(|| {
                                "a repository changed while the project was created; retry".into()
                            }),
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        let new = NewProject {
            name: ProjectName::parse(&draft.name).expect("validated name"),
            primary_repo_id: repos[draft.primary].id,
            repos,
            setup_source: draft.setup_source,
            default_agent: draft.default_agent.clone(),
        };
        let setup_source = draft.setup_source;
        let mut setup_error: Option<CommandError> = None;
        let mut prepare = |stage: &Path| -> Result<(), DataError> {
            if setup_source != SetupSource::Project {
                return Ok(());
            }
            match crate::command::project::setup::scaffold_project_setup(stage) {
                Ok(_) => Ok(()),
                Err(e) => {
                    let message = e.to_string();
                    setup_error = Some(e);
                    Err(DataError::Other(message))
                }
            }
        };
        let record = match self.store.create_with_setup(new, &mut prepare) {
            Ok(record) => record,
            Err(e) => {
                return Err(match setup_error {
                    Some(setup) => setup.into(),
                    None => e.into(),
                })
            }
        };
        match self.approve_record(&record) {
            Ok(record) => Ok(ProjectView { record }),
            Err(mut error) => {
                // Roll back: an unapproved partial project must not remain.
                if let Err(cleanup) = self.store.discard_unapproved_created(&record) {
                    tracing::warn!(error = %cleanup, "could not remove unapproved project after a failed create");
                    let recovery = if self.authorizer.is_local_owner() {
                        format!(" The unapproved project folder at {} could not be removed: {cleanup}. Inspect and repair or restore that folder before retrying creation.", record.dir.display())
                    } else {
                        " An unapproved project folder remains; ask the local owner to inspect and repair or restore it before retrying creation.".into()
                    };
                    error.message.push_str(&recovery);
                }
                Err(error)
            }
        }
    }

    /// One revision-checked metadata edit; the complete resulting binding
    /// set is authorized for this caller before anything is written.
    pub fn edit(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
        edit: ProjectEdit,
    ) -> Result<ProjectView, ProjectOpError> {
        self.refuse_observer()?;
        let record = self.store.find(id)?;
        if &record.revision != expected {
            return Err(ProjectStoreError::RevisionConflict {
                expected: expected.clone(),
                actual: record.revision.clone(),
            }
            .into());
        }
        if record.status != ProjectStatus::Ready {
            return Err(ProjectOpError::new(
                "project_needs_approval",
                format!(
                    "project {} changed outside awman; the local owner must review and approve it with `awman project approve {}`, then retry the edit",
                    record.metadata.name,
                    super::actions::shell_quote(record.metadata.name.as_str())
                ),
            ));
        }
        let mut metadata = record.metadata.clone();
        match edit {
            ProjectEdit::Rename { name } => {
                metadata.name = ProjectName::parse(&name).map_err(|e| ProjectOpError {
                    code: "project_name_invalid",
                    message: e.to_string(),
                    issues: vec![ProjectIssue::new(
                        "project_name_invalid",
                        ProjectField::Name,
                        e.to_string(),
                    )],
                })?;
            }
            ProjectEdit::AddRepo { repo } => {
                let mut issues = vec![];
                let index = metadata.repos.len();
                let resolved = self.resolve_repos(
                    std::slice::from_ref(&repo),
                    &metadata.repos,
                    index,
                    &mut issues,
                );
                if !issues.is_empty() {
                    return Err(ProjectOpError {
                        code: static_code(&issues[0].code),
                        message: issues[0].message.clone(),
                        issues,
                    });
                }
                let r = resolved.into_iter().next().flatten().ok_or_else(|| {
                    ProjectOpError::new(
                        "project_binding_unavailable",
                        "repository could not be resolved; check that its directory still exists and is accessible, then add it again",
                    )
                })?;
                metadata.repos.push(RepoBinding {
                    id: RepoBindingId::new(),
                    slug: r.slug,
                    source: BindingSource::Local { root: r.root },
                    mount_scope: r.mount_scope,
                });
            }
            ProjectEdit::RemoveRepo { repo } => {
                if repo == metadata.primary_repo_id {
                    return Err(ProjectOpError::new(
                        "project_primary_required",
                        "choose another default primary before removing this repository",
                    ));
                }
                let before = metadata.repos.len();
                metadata.repos.retain(|r| r.id != repo);
                if metadata.repos.len() == before {
                    return Err(ProjectOpError::new(
                        "project_binding_unavailable",
                        "the project has no such repository; refresh the project details and choose a currently listed repository",
                    ));
                }
            }
            ProjectEdit::SetPrimary { repo } => {
                if metadata.binding(repo).is_none() {
                    return Err(ProjectOpError::new(
                        "project_binding_unavailable",
                        "the project has no such repository; refresh the project details and choose a currently listed repository",
                    ));
                }
                metadata.primary_repo_id = repo;
            }
            ProjectEdit::SetSetupSource { source } => metadata.setup_source = source,
        }
        metadata
            .validate()
            .map_err(|e| ProjectOpError::new(e.code(), e.to_string()))?;
        // The whole result must be within this caller's authority before it
        // becomes the approved metadata.
        self.binder()
            .authorize_bindings(&metadata, &self.authorizer)?;
        let mut file = record.settings.clone();
        file.project = Some(metadata);
        Ok(ProjectView {
            record: self.save_and_approve(id, expected, &file)?,
        })
    }

    /// Write one complete project file against `expected` and record its
    /// approval for this caller in the same locked operation, or change
    /// nothing (WI 0118). The written record is re-authorized binding by
    /// binding before its approval is recorded.
    pub(crate) fn save_and_approve(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
        file: &crate::data::config::ConfigFile,
    ) -> Result<ProjectRecord, ProjectOpError> {
        self.refuse_observer()?;
        self.reconcile_before_mutation(id);
        let mut auth_error: Option<ProjectOpError> = None;
        let mut authorize = |written: &ProjectRecord| {
            let checked = self
                .binder()
                .authorize_bindings(&written.metadata, &self.authorizer)
                .map_err(ProjectOpError::from)
                .and_then(|_| {
                    AuthorizedProjectAccess::checked(
                        written,
                        self.authorizer.principal().into(),
                        ProjectAction::Approve,
                    )
                    .map_err(|e| ProjectOpError::new("project_unavailable", e.to_string()))
                });
            checked.map_err(|e| {
                let message = e.message.clone();
                auth_error = Some(e);
                ProjectStoreError::NeedsApproval(message)
            })
        };
        let saved = self
            .store
            .save_candidate(id, expected, file, &mut authorize);
        match saved {
            Ok(record) => Ok(record),
            Err(e) => Err(auth_error.take().unwrap_or_else(|| e.into())),
        }
    }

    /// Re-validate every binding of an externally edited project and record
    /// its metadata as approved. Local owner only.
    pub fn approve(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
    ) -> Result<ProjectView, ProjectOpError> {
        self.refuse_observer()?;
        if !self.authorizer.is_local_owner() {
            return Err(not_local_owner("approve"));
        }
        let record = self.store.find(id)?;
        self.reconcile_before_mutation(id);
        if &record.revision != expected {
            return Err(ProjectStoreError::RevisionConflict {
                expected: expected.clone(),
                actual: record.revision.clone(),
            }
            .into());
        }
        Ok(ProjectView {
            record: self.approve_record(&record)?,
        })
    }

    /// Remove the project folder (never bound repositories or context).
    /// Refused while any session, job or setup writer holds a lease.
    pub fn delete(&self, id: ProjectId, expected: &ProjectRevision) -> Result<(), ProjectOpError> {
        self.refuse_observer()?;
        if !self.authorizer.is_local_owner() {
            return Err(not_local_owner("delete"));
        }
        self.reconcile_before_mutation(id);
        Ok(self.store.delete(id, expected)?)
    }
}

/// Issue codes are produced from a closed set; map them back to statics.
pub(crate) fn static_code(code: &str) -> &'static str {
    const CODES: &[&str] = &[
        "project_name_invalid",
        "project_name_conflict",
        "project_no_bindings",
        "project_primary_required",
        "project_slug_invalid",
        "project_slug_conflict",
        "project_binding_overlap",
        "project_binding_submodule",
        "project_binding_unauthorized",
        "project_binding_unavailable",
        "project_root_not_absolute",
        "project_mount_scope_required",
        "project_repo_config_invalid",
    ];
    CODES
        .iter()
        .find(|c| **c == code)
        .copied()
        .unwrap_or("project_invalid")
}

/// A revision as a frontend echoes it back (opaque lowercase hex).
pub fn revision_from_wire(text: &str) -> ProjectRevision {
    serde_json::from_value(serde_json::Value::String(text.trim().to_ascii_lowercase()))
        .expect("a revision is a transparent string")
}
