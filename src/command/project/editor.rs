//! Project editor service: baseline, whole-candidate preview and the atomic
//! batch save (WI 0118, F11).
//!
//! Wire types are in `data::project::editor`; this module holds the policy.
//! Contract (`aspec/architecture/security.md`, "Project editor batch save"):
//! validate the entire candidate, reauthorize every resulting binding and
//! restrictive setting, then write the one project file once against the
//! candidate's opening revision under the existing lock/lease order
//! (lifecycle, catalogue, project, approval). Owner-only config changes in a
//! non-owner candidate refuse the whole candidate. No partial save exists.
//!
//! The frame protocol (`ProjectRequest::EditorOpen|EditorPreview|EditorSave`)
//! and the HTTP routes (`/v1/projects/{id}/editor[...]`) call [`ProjectEditor`].
use super::actions::{shell_quote, ProjectActions};
use super::approval_diff::ApprovalReview;
use super::ops::{revision_from_wire, ProjectOpError, ProjectOperations, RepoDraft, HIDDEN_PATH};
use crate::command::commands::mount_scope::MountScope;
use crate::command::error::CommandError;
use crate::data::config::{
    config_json::config_field_json,
    file::{ConfigFile, FileKind},
};
use crate::data::project::ProjectErrorCode;
use crate::data::project::{
    lease::ProjectUseOwner, paths::repo_guest_path, reconcile::ReconcileReport, AffectedBinding,
    BindingEffect, BindingSource, CandidatePrimary, CandidateRepo, EditorRepo, PendingChange,
    ProjectBatchSave, ProjectEditorBaseline, ProjectEditorCandidate, ProjectEditorField,
    ProjectEditorIssue, ProjectEditorPreview, ProjectId, ProjectManagementAction, ProjectMetadata,
    ProjectName, ProjectRecord, ProjectSettingsContext, ProjectSettingsError, ProjectSettingsView,
    ProjectStatus, ProjectStoreError, RepoBinding, RepoBindingId, PROJECT_SCHEMA_VERSION,
};
use crate::data::session::GitRootResolver;
use std::collections::BTreeSet;

/// The editor's Layer 2 entry point for every frontend. It borrows the same
/// [`ProjectOperations`] (store, Git engine, environment and the caller's
/// binding authorizer) the other project operations use.
pub struct ProjectEditor<'a, 'o> {
    ops: &'o ProjectOperations<'a>,
}

/// The result of validating one candidate against one current record.
struct Evaluation {
    settings: Option<ProjectSettingsView>,
    issues: Vec<ProjectEditorIssue>,
    /// The complete file a save would write (only when there are no issues).
    file: Option<ConfigFile>,
    metadata_changes: Vec<PendingChange>,
    config_changes: Vec<PendingChange>,
    affected: Vec<AffectedBinding>,
    /// Whether the candidate differs from the current file at all.
    changed: bool,
}

fn issue(
    code: ProjectErrorCode,
    field: ProjectEditorField,
    message: impl Into<String>,
) -> ProjectEditorIssue {
    ProjectEditorIssue {
        code,
        field,
        message: message.into(),
    }
}

/// The opening revision as frontends echo it (opaque lowercase hex).
fn same_revision(candidate: &str, record: &ProjectRecord) -> bool {
    candidate
        .trim()
        .eq_ignore_ascii_case(record.revision.as_str())
}

impl<'a, 'o> ProjectEditor<'a, 'o> {
    pub fn new(ops: &'o ProjectOperations<'a>) -> Self {
        Self { ops }
    }

    /// A fresh, verified record the caller may see, or "not found".
    fn visible_record(&self, id: ProjectId) -> Result<ProjectRecord, ProjectOpError> {
        let record = self.ops.store().find(id)?;
        if !self.ops.visible(&record) {
            return Err(ProjectStoreError::NotFound(id.to_string()).into());
        }
        Ok(record)
    }

    /// A visible record, after clearing any crashed use that can be proven
    /// gone: a marker left by a crash must not keep the editor read-only.
    fn reconciled_record(
        &self,
        id: ProjectId,
    ) -> Result<(ProjectRecord, ReconcileReport), ProjectOpError> {
        let record = self.visible_record(id)?;
        let report = self.ops.reconcile_before_mutation(id);
        Ok((record, report))
    }

    /// What the editor shows before any change (filtered for the caller).
    pub fn open(&self, id: ProjectId) -> Result<ProjectEditorBaseline, ProjectOpError> {
        let (record, _) = self.reconciled_record(id)?;
        Ok(self.baseline_of(&record))
    }

    /// The baseline for one record and this caller.
    pub fn baseline_of(&self, record: &ProjectRecord) -> ProjectEditorBaseline {
        let authorizer = self.ops.authorizer();
        let owner = authorizer.is_local_owner();
        let approved = record.status == ProjectStatus::Ready;
        let repos = record
            .metadata
            .repos
            .iter()
            .map(|r| EditorRepo {
                id: r.id,
                slug: r.slug.to_string(),
                source: display_source(r, &|p| authorizer.may_see(p)),
                mount_scope: r.mount_scope,
                guest_path: repo_guest_path(&r.slug).display().to_string(),
                is_primary: r.id == record.metadata.primary_repo_id,
            })
            .collect();
        // Project configuration is the local owner's alone (like
        // `config --project`); an unapproved record's bindings are never
        // read for configuration.
        let actions = ProjectActions::for_authorizer(authorizer)
            .observer(self.ops.is_observer())
            .with_leases(self.ops.store().leases())
            .project(record);
        let settings = (owner && approved).then(|| {
            self.settings_view(
                record,
                CandidatePrimary::Existing(record.metadata.primary_repo_id),
                actions.is_available(ProjectManagementAction::EditConfig),
            )
        });
        let approval_review = if owner && !approved {
            ApprovalReview::new(self.ops).review_record(record).ok()
        } else {
            None
        };
        ProjectEditorBaseline {
            project_id: record.metadata.id,
            revision: record.revision.to_string(),
            name: record.metadata.name.to_string(),
            project_dir: if owner {
                record.dir.display().to_string()
            } else {
                HIDDEN_PATH.into()
            },
            repos,
            primary: record.metadata.primary_repo_id,
            setup_source: record.metadata.setup_source,
            config: settings
                .as_ref()
                .map(|v| v.entries.clone())
                .unwrap_or_default(),
            settings_context: settings.as_ref().map(|v| v.context.clone()),
            settings_error: settings.and_then(|v| v.error),
            actions,
            approval_review,
            read_only: !approved || self.ops.is_observer(),
        }
    }

    fn settings_view(
        &self,
        record: &ProjectRecord,
        primary: CandidatePrimary,
        writable: bool,
    ) -> ProjectSettingsView {
        let context = ProjectSettingsContext {
            setup_source: record.metadata.setup_source,
            primary,
            project_file: Some(record.config_path.display().to_string()),
        };
        match crate::command::commands::config::project_config_entries(self.ops.env(), record) {
            Ok(mut entries) => {
                if !writable {
                    for entry in &mut entries {
                        entry.settable = false;
                        entry.meta.capabilities = Default::default();
                    }
                }
                ProjectSettingsView { context, entries, error: None }
            }
            Err(error) => ProjectSettingsView { context, entries: vec![], error: Some(ProjectSettingsError {
                message: error.to_string(),
                recovery: "Repair the reported configuration in its source file or remove the conflicting project override, then reload settings. Your metadata draft is preserved.".into(),
            }) },
        }
    }

    /// Validate one whole candidate without writing anything.
    pub fn preview(
        &self,
        id: ProjectId,
        candidate: &ProjectEditorCandidate,
    ) -> Result<ProjectEditorPreview, ProjectOpError> {
        let (record, report) = self.reconciled_record(id)?;
        let eval = self.evaluate(&record, candidate, &report);
        Ok(ProjectEditorPreview {
            ok: eval.issues.is_empty(),
            baseline_revision: record.revision.to_string(),
            issues: eval.issues,
            metadata_changes: eval.metadata_changes,
            config_changes: eval.config_changes,
            affected_bindings: eval.affected,
            settings: eval.settings,
        })
    }

    /// Commit one whole candidate, or nothing. A refusal that the user can
    /// correct is `Ok(ProjectBatchSave::Refused { .. })` so the frontend
    /// keeps its draft and shows field-level issues.
    pub fn save(
        &self,
        id: ProjectId,
        candidate: &ProjectEditorCandidate,
    ) -> Result<ProjectBatchSave, ProjectOpError> {
        let (record, report) = self.reconciled_record(id)?;
        let eval = self.evaluate(&record, candidate, &report);
        if !eval.issues.is_empty() {
            return Ok(self.refused(id, eval.issues));
        }
        if !eval.changed {
            return Ok(ProjectBatchSave::Saved {
                revision: record.revision.to_string(),
                baseline: Box::new(self.baseline_of(&record)),
            });
        }
        let file = eval
            .file
            .expect("an issue-free evaluation carries its file");
        let expected = revision_from_wire(&candidate.opening_revision);
        match self.ops.save_and_approve(id, &expected, &file) {
            Ok(saved) => Ok(ProjectBatchSave::Saved {
                revision: saved.revision.to_string(),
                baseline: Box::new(self.baseline_of(&saved)),
            }),
            Err(e) if e.code == ProjectErrorCode::ProjectNotFound => Err(e),
            Err(e) => Ok(self.refused(id, vec![issue_of_error(&e)])),
        }
    }

    fn refused(&self, id: ProjectId, issues: Vec<ProjectEditorIssue>) -> ProjectBatchSave {
        ProjectBatchSave::Refused {
            issues,
            baseline: self
                .visible_record(id)
                .ok()
                .map(|r| Box::new(self.baseline_of(&r))),
        }
    }

    /// Validate `candidate` as a whole against the current `record`.
    fn evaluate(
        &self,
        record: &ProjectRecord,
        candidate: &ProjectEditorCandidate,
        report: &ReconcileReport,
    ) -> Evaluation {
        let mut eval = Evaluation {
            settings: None,
            issues: vec![],
            file: None,
            metadata_changes: vec![],
            config_changes: vec![],
            affected: vec![],
            changed: false,
        };
        let owner = self.ops.authorizer().is_local_owner();
        if self.ops.is_observer() {
            eval.issues.push(issue(
                ProjectErrorCode::ProjectObserverForbidden,
                ProjectEditorField::Authority,
                "read-only observers cannot change projects; open an interactive owner session or ask the local owner to make the change",
            ));
            return eval;
        }
        // Owner-only content refuses the whole candidate: its metadata part
        // is not evaluated, let alone applied.
        if candidate.touches_owner_only_config() && !owner {
            eval.issues.push(issue(
                ProjectErrorCode::ProjectOwnerOnly,
                ProjectEditorField::Authority,
                "project settings can only be changed by the local owner; nothing was saved. \
                 Ask the owner to make this change on the machine that owns the project",
            ));
            return eval;
        }
        if !same_revision(&candidate.opening_revision, record) {
            eval.issues.push(issue(
                ProjectErrorCode::ProjectRevisionConflict,
                ProjectEditorField::Revision,
                REVISION_CONFLICT,
            ));
        }
        if record.status != ProjectStatus::Ready {
            eval.issues.push(issue(
                ProjectErrorCode::ProjectNeedsApproval,
                ProjectEditorField::General,
                format!(
                    "this project changed outside awman; the local owner must review and approve it with `awman project approve {}` before editing. Your draft has not been saved",
                    shell_quote(record.metadata.name.as_str())
                ),
            ));
        }
        match self
            .ops
            .store()
            .leases()
            .outstanding_uses(record.metadata.id)
        {
            Ok(uses)
                if uses
                    .iter()
                    .any(|u| matches!(u.owner, ProjectUseOwner::WritableSetup(_))) =>
            {
                let hints: BTreeSet<&str> = report
                    .uses
                    .iter()
                    .filter(|result| {
                        result.blocked.is_some()
                            && matches!(result.record.owner, ProjectUseOwner::WritableSetup(_))
                            && uses.contains(&result.record)
                    })
                    .filter_map(|result| result.recovery_hint.as_deref())
                    .collect();
                let message = if hints.is_empty() {
                    "this project has an outstanding writable setup lease; finish any active chat, workflow or setup refresh, then check again".into()
                } else {
                    format!(
                        "Project setup is still protected. {}",
                        hints.into_iter().collect::<Vec<_>>().join(" ")
                    )
                };
                eval.issues
                    .push(issue(ProjectErrorCode::ProjectInUse, ProjectEditorField::Lease, message))
            }
            Ok(_) => {}
            Err(e) => eval.issues.push(issue(
                ProjectErrorCode::ProjectInUse,
                ProjectEditorField::Lease,
                format!("project use could not be checked: {e}; check access to awman's private state directory and retry; do not remove lease records to bypass the check"),
            )),
        }

        // Ordinary configuration (owner-only; checked above). Applied to a
        // copy of the current document first so every refused key is
        // reported even when the metadata part is incomplete.
        let mut document = record.settings.to_value();
        for (key, code, message) in crate::command::commands::config::apply_project_config_changes(
            &record.metadata.name,
            &mut document,
            &candidate.config,
        ) {
            eval.issues
                .push(issue(code, ProjectEditorField::Config(key), message));
        }

        // Name.
        let base = &record.metadata;
        let name = match ProjectName::parse(&candidate.metadata.name) {
            Ok(name) => {
                if self.ops.store().discover().projects.iter().any(|p| {
                    p.metadata.id != base.id
                        && p.metadata.name.collation_key() == name.collation_key()
                }) {
                    eval.issues.push(issue(
                        ProjectErrorCode::ProjectNameConflict,
                        ProjectEditorField::Name,
                        format!(
                            "a project named {name} already exists; choose a different name, for example with `awman project edit {} --name NEW-NAME`",
                            shell_quote(base.name.as_str())
                        ),
                    ));
                }
                Some(name)
            }
            Err(e) => {
                eval.issues.push(issue(
                    ProjectErrorCode::ProjectNameInvalid,
                    ProjectEditorField::Name,
                    e.to_string(),
                ));
                None
            }
        };

        // Repositories: kept bindings by ID, new ones resolved like creation.
        let mut slots: Vec<Option<RepoBinding>> = vec![None; candidate.metadata.repos.len()];
        let mut scope_changed: BTreeSet<RepoBindingId> = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut drafts = vec![];
        let mut draft_slot = vec![];
        for (i, repo) in candidate.metadata.repos.iter().enumerate() {
            match repo {
                CandidateRepo::Existing { id, mount_scope } => {
                    if !seen.insert(*id) {
                        eval.issues.push(issue(
                            ProjectErrorCode::ProjectBindingDuplicate,
                            ProjectEditorField::Repo(i),
                            "this repository is listed twice; remove the duplicate entry before saving",
                        ));
                        continue;
                    }
                    let Some(binding) = base.binding(*id) else {
                        eval.issues.push(issue(
                            ProjectErrorCode::ProjectBindingUnavailable,
                            ProjectEditorField::Repo(i),
                            "the project has no such repository; review the refreshed project and remove this stale entry or add the intended directory again",
                        ));
                        continue;
                    };
                    let mut binding = binding.clone();
                    if let Some(scope) = mount_scope.filter(|s| *s != binding.mount_scope) {
                        match self.rescope(&binding, scope) {
                            Ok(()) => {
                                binding.mount_scope = scope;
                                scope_changed.insert(binding.id);
                            }
                            Err(message) => {
                                eval.issues.push(issue(
                                    ProjectErrorCode::ProjectMountScopeInvalid,
                                    ProjectEditorField::Repo(i),
                                    message,
                                ));
                                continue;
                            }
                        }
                    }
                    slots[i] = Some(binding);
                }
                CandidateRepo::New { repo } => {
                    drafts.push(RepoDraft::from(repo.clone()));
                    draft_slot.push(i);
                }
            }
        }
        if !drafts.is_empty() {
            let kept: Vec<RepoBinding> = slots.iter().flatten().cloned().collect();
            let mut found = vec![];
            let resolved = self.ops.resolve_repos(&drafts, &kept, 0, &mut found);
            for problem in found {
                use super::ops::ProjectField as F;
                let field = match problem.field {
                    F::Repo(j) | F::Slug(j) => {
                        draft_slot.get(j).map_or(ProjectEditorField::General, |i| {
                            ProjectEditorField::Repo(*i)
                        })
                    }
                    F::Name => ProjectEditorField::Name,
                    F::Primary => ProjectEditorField::Primary,
                    F::SetupSource => ProjectEditorField::SetupSource,
                    F::DefaultAgent | F::General => ProjectEditorField::General,
                };
                eval.issues
                    .push(issue(problem.code, field, problem.message));
            }
            for (j, r) in resolved.into_iter().enumerate() {
                if let Some(r) = r {
                    slots[draft_slot[j]] = Some(RepoBinding {
                        id: RepoBindingId::new(),
                        slug: r.slug,
                        source: BindingSource::Local { root: r.root },
                        mount_scope: r.mount_scope,
                    });
                }
            }
        }
        if candidate.metadata.repos.is_empty() {
            eval.issues.push(issue(
                ProjectErrorCode::ProjectNoBindings,
                ProjectEditorField::General,
                format!(
                    "keep at least one repository or working directory; add one with `awman project edit {} --add-repo PATH`",
                    shell_quote(base.name.as_str())
                ),
            ));
        }

        // Primary.
        let primary = match &candidate.metadata.primary {
            CandidatePrimary::Existing(id) => {
                slots.iter().flatten().any(|b| b.id == *id).then_some(*id)
            }
            CandidatePrimary::Index(i) => slots.get(*i).and_then(|s| s.as_ref()).map(|b| b.id),
            CandidatePrimary::Unselected => None,
        };
        if primary.is_none() {
            eval.issues.push(issue(
                ProjectErrorCode::ProjectPrimaryRequired,
                ProjectEditorField::Primary,
                "choose one of the project's repositories as the default primary before saving",
            ));
        }

        let (Some(name), Some(primary)) = (name, primary) else {
            return eval;
        };
        if slots.iter().any(Option::is_none) {
            return eval;
        }
        let metadata = ProjectMetadata {
            schema_version: PROJECT_SCHEMA_VERSION,
            id: base.id,
            name,
            repos: slots.into_iter().flatten().collect(),
            primary_repo_id: primary,
            setup_source: candidate.metadata.setup_source,
        };
        let metadata_valid = match metadata.validate() {
            Ok(()) => true,
            Err(e) => {
                eval.issues
                    .push(issue(e.code(), ProjectEditorField::General, e.to_string()));
                false
            }
        };
        // The whole resulting binding set must be within this caller's
        // authority, exactly as at creation.
        let authorized = match self
            .ops
            .binder()
            .authorize_bindings(&metadata, self.ops.authorizer())
        {
            Ok(_) => true,
            Err(e) => {
                eval.issues.push(authority_issue(&e, &metadata, candidate));
                false
            }
        };

        // Refresh applicability from authorized candidate metadata, but keep
        // saved values/effective provenance separate from the staged settings.
        if owner
            && record.status == ProjectStatus::Ready
            && metadata_valid
            && authorized
            && same_revision(&candidate.opening_revision, record)
        {
            let mut context_record = record.clone();
            context_record.metadata = metadata.clone();
            context_record.settings.project = Some(metadata.clone());
            let writable = ProjectActions::for_authorizer(self.ops.authorizer())
                .observer(self.ops.is_observer())
                .with_leases(self.ops.store().leases())
                .project(&context_record)
                .is_available(ProjectManagementAction::EditConfig);
            let mut settings = self.settings_view(
                &context_record,
                candidate.metadata.primary.clone(),
                writable,
            );
            if metadata.primary_repo_id != base.primary_repo_id
                || metadata.setup_source != base.setup_source
            {
                for entry in &mut settings.entries {
                    let label = "This effective view resolves saved settings with the previewed setup source and primary; staged settings are not applied to this view.";
                    entry.meta.help = Some(match entry.meta.help.take() {
                        Some(help) => format!("{help} {label}"),
                        None => label.into(),
                    });
                }
            }
            eval.settings = Some(settings);
        }

        let file = match ConfigFile::from_value(document, FileKind::Project) {
            Ok(mut file) => {
                file.project = Some(metadata.clone());
                match ConfigFile::from_value(file.to_value(), FileKind::Project) {
                    Ok(file) => Some(file),
                    // Invalid metadata is already reported above, with its
                    // own remediation; do not report it twice.
                    Err(_) if !metadata_valid => None,
                    Err(e) => {
                        eval.issues.push(issue(
                            ProjectErrorCode::ProjectConfigInvalid,
                            ProjectEditorField::General,
                            format!("{e}; {CONFIG_REMEDIATION}"),
                        ));
                        None
                    }
                }
            }
            Err(e) => {
                eval.issues.push(issue(
                    ProjectErrorCode::ProjectConfigInvalid,
                    ProjectEditorField::General,
                    format!("{e}; {CONFIG_REMEDIATION}"),
                ));
                None
            }
        };

        // Restrictive settings: resolve the configuration a session of the
        // resulting project would load (every bound repository's
        // narrowing-only policies included).
        if let Some(file) = &file {
            if eval.issues.is_empty() {
                let mut would_be = record.clone();
                would_be.metadata = metadata.clone();
                would_be.settings = file.clone();
                match crate::command::commands::config::resolve_project_config(
                    self.ops.env(),
                    &would_be,
                ) {
                    Ok(config) => {
                        // Only names this candidate introduces are checked
                        // against other layers; variants that already coexist
                        // under whole-map replacement remain valid.
                        if let Err(e) =
                            crate::command::commands::config::validate_introduced_map_names(
                                config.layers(),
                                &record.settings.to_value(),
                                &file.to_value(),
                            )
                        {
                            eval.issues.push(issue(
                                ProjectErrorCode::ProjectConfigValueInvalid,
                                ProjectEditorField::General,
                                format!("{e}; choose a name that differs by more than '-' versus '_', or edit the existing member"),
                            ));
                        }
                        if let Some(RepoBinding {
                            source: BindingSource::Local { root },
                            ..
                        }) = metadata.binding(metadata.primary_repo_id)
                        {
                            let setup_root = match metadata.setup_source {
                                crate::data::project::SetupSource::Project => &record.dir,
                                crate::data::project::SetupSource::PrimaryRepo => root,
                            };
                            if let Err(e) = config.validate_setup_paths(root, setup_root) {
                                eval.issues.push(issue(
                                    ProjectErrorCode::ProjectConfigValueInvalid,
                                    ProjectEditorField::Config("runtime.dockerfile".into()),
                                    if owner { e.to_string() } else {
                                        "The effective runtime.dockerfile is invalid for the selected setup root; ask the local owner to correct or remove its supplying override, then retry.".into()
                                    },
                                ));
                            }
                        }
                    }
                    Err(e) => {
                        let message = e.to_string();
                        let field = if message.contains("workflows.dynamic.guidance") {
                            ProjectEditorField::Config("workflows.dynamic.guidance".into())
                        } else {
                            ProjectEditorField::General
                        };
                        eval.issues.push(issue(ProjectErrorCode::ProjectConfigInvalid, field,
                            if owner { format!("{e}; correct the reported configuration in its source file or remove the conflicting project override, then retry") }
                            else { "The effective project configuration could not be resolved; ask the local owner to repair the source configuration, then retry.".into() }));
                    }
                }
            }
        }

        eval.metadata_changes = metadata_changes(base, &metadata, &scope_changed, candidate);
        eval.config_changes = config_changes(record, candidate);
        eval.affected = affected_bindings(base, &metadata, &scope_changed);
        if let Some(file) = &file {
            eval.changed = file.to_value() != record.settings.to_value();
        }
        if eval.issues.is_empty() {
            eval.file = file;
        }
        eval
    }

    /// Whether `binding` may keep its root under `scope`. A scope that would
    /// bind a different directory is a removal plus an addition instead.
    fn rescope(
        &self,
        binding: &RepoBinding,
        scope: crate::data::project::BindingMountScope,
    ) -> Result<(), String> {
        let BindingSource::Local { root } = &binding.source else {
            return Err("a remote binding has no mount scope to change; bind a local checkout before choosing directory or Git-root scope".into());
        };
        let canonical = root
            .canonicalize()
            .map_err(|e| format!("cannot open {}: {e}; restore access to this checkout or replace its binding before changing mount scope", root.display()))?;
        let git_root = GitRootResolver::resolve(self.ops.git(), &canonical)
            .ok()
            .and_then(|r| r.canonicalize().ok());
        let (resolved, _) =
            MountScope::resolve_binding(&canonical, git_root.as_deref(), Some(scope))
                .map_err(|e| e.to_string())?;
        if &resolved != root {
            return Err(format!(
                "that mount scope would bind {} instead of {}; remove this repository and add the other directory",
                resolved.display(),
                root.display()
            ));
        }
        Ok(())
    }
}

fn display_source(repo: &RepoBinding, may_see: &dyn Fn(&std::path::Path) -> bool) -> String {
    match &repo.source {
        BindingSource::Local { root } if may_see(root) => root.display().to_string(),
        BindingSource::Local { .. } => HIDDEN_PATH.into(),
        BindingSource::Remote { repo_url, .. } => repo_url.clone(),
    }
}

/// A binding authorization error as a field-level issue on the candidate
/// repository it names.
fn authority_issue(
    error: &CommandError,
    metadata: &ProjectMetadata,
    candidate: &ProjectEditorCandidate,
) -> ProjectEditorIssue {
    let slug = match error {
        CommandError::ProjectBindingUnauthorized { slug, .. }
        | CommandError::ProjectBindingUnavailable { slug, .. } => Some(slug.as_str()),
        _ => None,
    };
    let field = slug
        .and_then(|slug| metadata.repos.iter().position(|r| r.slug.as_str() == slug))
        .filter(|i| *i < candidate.metadata.repos.len())
        .map_or(ProjectEditorField::Authority, ProjectEditorField::Repo);
    issue(ProjectOpError::code_of(error), field, error.to_string())
}

/// The editor's own wording for a stale draft.
const REVISION_CONFLICT: &str = "the project changed since this edit started; your draft is kept. Review the latest project, then save again";

/// How to fix a project configuration document that does not validate.
const CONFIG_REMEDIATION: &str =
    "correct the reported setting or remove its project override, then retry";

/// A store or operation refusal at save time as a field-level issue.
fn issue_of_error(e: &ProjectOpError) -> ProjectEditorIssue {
    let field = match e.code {
        ProjectErrorCode::ProjectRevisionConflict => ProjectEditorField::Revision,
        ProjectErrorCode::ProjectInUse => ProjectEditorField::Lease,
        ProjectErrorCode::ProjectNameConflict | ProjectErrorCode::ProjectNameInvalid => {
            ProjectEditorField::Name
        }
        ProjectErrorCode::ProjectBindingUnauthorized
        | ProjectErrorCode::ProjectObserverForbidden => ProjectEditorField::Authority,
        _ => ProjectEditorField::General,
    };
    let message = if e.code == ProjectErrorCode::ProjectRevisionConflict {
        REVISION_CONFLICT.to_string()
    } else {
        e.message.clone()
    };
    issue(e.code, field, message)
}

fn slug_of(metadata: &ProjectMetadata, id: RepoBindingId) -> String {
    metadata
        .binding(id)
        .map(|b| b.slug.to_string())
        .unwrap_or_else(|| id.to_string())
}

fn source_text(repo: &RepoBinding) -> String {
    match &repo.source {
        BindingSource::Local { root } => root.display().to_string(),
        BindingSource::Remote { repo_url, .. } => repo_url.clone(),
    }
}

fn metadata_changes(
    before: &ProjectMetadata,
    after: &ProjectMetadata,
    scope_changed: &BTreeSet<RepoBindingId>,
    candidate: &ProjectEditorCandidate,
) -> Vec<PendingChange> {
    let mut out = vec![];
    if before.name != after.name {
        out.push(PendingChange {
            field: ProjectEditorField::Name,
            label: "Name".into(),
            from: Some(before.name.to_string()),
            to: Some(after.name.to_string()),
        });
    }
    for old in &before.repos {
        if after.binding(old.id).is_none() {
            out.push(PendingChange {
                field: ProjectEditorField::General,
                label: format!("Remove repository {}", old.slug),
                from: Some(source_text(old)),
                to: None,
            });
        }
    }
    for (i, new) in after.repos.iter().enumerate() {
        let field = if i < candidate.metadata.repos.len() {
            ProjectEditorField::Repo(i)
        } else {
            ProjectEditorField::General
        };
        match before.binding(new.id) {
            None => out.push(PendingChange {
                field,
                label: format!("Add repository {}", new.slug),
                from: None,
                to: Some(source_text(new)),
            }),
            Some(old) if scope_changed.contains(&new.id) => out.push(PendingChange {
                field,
                label: format!("Mount scope of {}", new.slug),
                from: Some(format!("{:?}", old.mount_scope)),
                to: Some(format!("{:?}", new.mount_scope)),
            }),
            Some(_) => {}
        }
    }
    if before.primary_repo_id != after.primary_repo_id {
        out.push(PendingChange {
            field: ProjectEditorField::Primary,
            label: "Default primary".into(),
            from: Some(slug_of(before, before.primary_repo_id)),
            to: Some(slug_of(after, after.primary_repo_id)),
        });
    }
    if before.setup_source != after.setup_source {
        out.push(PendingChange {
            field: ProjectEditorField::SetupSource,
            label: "Setup source".into(),
            from: Some(before.setup_source.as_str().into()),
            to: Some(after.setup_source.as_str().into()),
        });
    }
    out
}

fn config_changes(
    record: &ProjectRecord,
    candidate: &ProjectEditorCandidate,
) -> Vec<PendingChange> {
    use crate::data::project::CandidateConfigChange;
    let current = record.settings.to_value();
    candidate
        .config
        .iter()
        .map(|change| PendingChange {
            field: ProjectEditorField::Config(change.key().to_string()),
            label: change.key().to_string(),
            // Typed, like `to`: a joined display string would hide entry
            // boundaries (an instruction containing a comma) in the review.
            from: config_field_json(&current, change.key()).map(|value| match value {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            }),
            to: match change {
                CandidateConfigChange::Set { value, .. } => Some(match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                }),
                CandidateConfigChange::Unset { .. } => None,
            },
        })
        .collect()
}

fn affected_bindings(
    before: &ProjectMetadata,
    after: &ProjectMetadata,
    scope_changed: &BTreeSet<RepoBindingId>,
) -> Vec<AffectedBinding> {
    let row = |r: &RepoBinding, id: Option<RepoBindingId>, effect| AffectedBinding {
        id,
        slug: r.slug.to_string(),
        source: source_text(r),
        mount_scope: r.mount_scope,
        guest_path: repo_guest_path(&r.slug).display().to_string(),
        effect,
    };
    let mut out: Vec<AffectedBinding> = after
        .repos
        .iter()
        .map(|r| match before.binding(r.id) {
            None => row(r, None, BindingEffect::Added),
            Some(_)
                if scope_changed.contains(&r.id)
                    || (r.id == after.primary_repo_id) != (r.id == before.primary_repo_id) =>
            {
                row(r, Some(r.id), BindingEffect::Changed)
            }
            Some(_) => row(r, Some(r.id), BindingEffect::Reauthorized),
        })
        .collect();
    out.extend(
        before
            .repos
            .iter()
            .filter(|r| after.binding(r.id).is_none())
            .map(|r| row(r, Some(r.id), BindingEffect::Removed)),
    );
    out
}

/// The candidate that leaves `baseline` unchanged: the starting point of a
/// draft (and of the CLI's `project edit`).
pub fn candidate_from_baseline(baseline: &ProjectEditorBaseline) -> ProjectEditorCandidate {
    ProjectEditorCandidate {
        opening_revision: baseline.revision.clone(),
        metadata: crate::data::project::CandidateMetadata {
            name: baseline.name.clone(),
            repos: baseline
                .repos
                .iter()
                .map(|r| CandidateRepo::Existing {
                    id: r.id,
                    mount_scope: None,
                })
                .collect(),
            primary: CandidatePrimary::Existing(baseline.primary),
            setup_source: baseline.setup_source,
        },
        config: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::project::{BindingMountScope, RepoSlug, SetupSource};

    fn binding(slug: &str) -> RepoBinding {
        RepoBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(slug).unwrap(),
            source: BindingSource::Local {
                root: format!("/work/{slug}").into(),
            },
            mount_scope: BindingMountScope::GitRoot,
        }
    }

    fn metadata(repos: Vec<RepoBinding>) -> ProjectMetadata {
        ProjectMetadata {
            schema_version: PROJECT_SCHEMA_VERSION,
            id: ProjectId::new(),
            name: ProjectName::parse("Shop").unwrap(),
            primary_repo_id: repos[0].id,
            repos,
            setup_source: SetupSource::PrimaryRepo,
        }
    }

    fn empty_candidate(m: &ProjectMetadata) -> ProjectEditorCandidate {
        ProjectEditorCandidate {
            opening_revision: "r".into(),
            metadata: crate::data::project::CandidateMetadata {
                name: m.name.to_string(),
                repos: vec![],
                primary: CandidatePrimary::Existing(m.primary_repo_id),
                setup_source: m.setup_source,
            },
            config: vec![],
        }
    }

    #[test]
    fn pending_changes_name_every_metadata_difference_once() {
        let before = metadata(vec![binding("app"), binding("lib")]);
        let mut after = before.clone();
        after.name = ProjectName::parse("Store").unwrap();
        let removed = after.repos.remove(1);
        let added = binding("api");
        after.repos.push(added.clone());
        after.repos[0].mount_scope = BindingMountScope::Directory;
        after.primary_repo_id = added.id;
        after.setup_source = SetupSource::Project;
        let scope: BTreeSet<_> = [after.repos[0].id].into();
        let mut candidate = empty_candidate(&before);
        candidate.metadata.repos = vec![
            CandidateRepo::Existing {
                id: after.repos[0].id,
                mount_scope: Some(BindingMountScope::Directory),
            },
            CandidateRepo::Existing {
                id: added.id,
                mount_scope: None,
            },
        ];
        let labels: Vec<_> = metadata_changes(&before, &after, &scope, &candidate)
            .into_iter()
            .map(|c| c.label)
            .collect();
        assert_eq!(
            labels,
            [
                "Name",
                "Remove repository lib",
                "Mount scope of app",
                "Add repository api",
                "Default primary",
                "Setup source"
            ]
        );
        let effects: Vec<_> = affected_bindings(&before, &after, &scope)
            .into_iter()
            .map(|a| (a.slug, a.effect))
            .collect();
        assert_eq!(
            effects,
            [
                ("app".to_string(), BindingEffect::Changed),
                ("api".to_string(), BindingEffect::Added),
                (removed.slug.to_string(), BindingEffect::Removed),
            ]
        );
    }

    #[test]
    fn save_errors_map_to_the_field_the_editor_marks() {
        let conflict = ProjectOpError::new(ProjectErrorCode::ProjectRevisionConflict, "x");
        assert_eq!(
            issue_of_error(&conflict).field,
            ProjectEditorField::Revision
        );
        let lease = ProjectOpError::new(ProjectErrorCode::ProjectInUse, "x");
        assert_eq!(issue_of_error(&lease).field, ProjectEditorField::Lease);
        let other = ProjectOpError::new(ProjectErrorCode::ProjectIo, "x");
        assert_eq!(issue_of_error(&other).field, ProjectEditorField::General);
    }

    #[test]
    fn an_unchanged_candidate_keeps_every_binding_by_id() {
        let m = metadata(vec![binding("app"), binding("lib")]);
        let baseline = ProjectEditorBaseline {
            project_id: m.id,
            revision: "rev".into(),
            name: "Shop".into(),
            project_dir: String::new(),
            repos: m
                .repos
                .iter()
                .map(|r| EditorRepo {
                    id: r.id,
                    slug: r.slug.to_string(),
                    source: String::new(),
                    mount_scope: r.mount_scope,
                    guest_path: String::new(),
                    is_primary: r.id == m.primary_repo_id,
                })
                .collect(),
            primary: m.primary_repo_id,
            setup_source: m.setup_source,
            config: vec![],
            settings_context: None,
            settings_error: None,
            actions: Default::default(),
            approval_review: None,
            read_only: false,
        };
        let c = candidate_from_baseline(&baseline);
        assert_eq!(c.opening_revision, "rev");
        assert_eq!(c.metadata.repos.len(), 2);
        assert!(!c.touches_owner_only_config());
    }
}
