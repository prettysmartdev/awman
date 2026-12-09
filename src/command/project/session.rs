//! Session membership and per-invocation project pinning (WI 0045 §6.2).
//!
//! Membership alone never confers filesystem access. Every invocation
//! re-resolves the stored project, requires an approved (`Ready`) record,
//! canonicalizes and authorizes every binding for the asking principal, and
//! only then pins the immutable [`ProjectPin`] onto the command's session.
use crate::data::project::ProjectErrorCode;
use crate::{
    command::{error::CommandError, session_create::SessionCreatePolicy},
    data::{
        config::env::EnvSnapshot,
        mount_authority::MountAuthority,
        project::*,
        session::{GitRootResolver, Session},
    },
    engine::git::GitEngine,
};
use std::path::{Path, PathBuf};

/// Who is asking, which decides how each binding is authorized.
pub enum BindingAuthorizer<'a> {
    /// CLI/TUI local owner: the metadata approval is the grant.
    LocalOwner,
    /// Web primary: every local root must lie inside a launch-context root.
    LaunchContext { roots: &'a [PathBuf] },
    /// API worker session: `SessionCreatePolicy::validate_workdir` per root.
    ApiPolicy {
        policy: &'a SessionCreatePolicy,
        git: &'a dyn GitRootResolver,
    },
    /// A session admitted by policy (API worker): only the roots its
    /// admission authorized, with their original authorities. A later edit
    /// of the project cannot widen such a session.
    Pinned { previous: &'a ProjectPin },
}

impl BindingAuthorizer<'_> {
    /// The principal recorded with an approval or authorized access.
    pub fn principal(&self) -> &'static str {
        match self {
            Self::LocalOwner => "local-owner",
            Self::LaunchContext { .. } => "web-primary",
            Self::ApiPolicy { .. } | Self::Pinned { .. } => "api-policy",
        }
    }
    pub fn is_local_owner(&self) -> bool {
        matches!(self, Self::LocalOwner)
    }
    /// Whether a host path may be shown to this caller.
    pub fn may_see(&self, path: &Path) -> bool {
        match self {
            Self::LocalOwner => true,
            Self::LaunchContext { roots } => roots.iter().any(|r| {
                let r = r.canonicalize().unwrap_or_else(|_| r.clone());
                path.starts_with(r)
            }),
            Self::ApiPolicy { policy, .. } => policy
                .workdirs
                .iter()
                .chain(&policy.workdir_roots)
                .any(|r| {
                    let r = r.canonicalize().unwrap_or_else(|_| r.clone());
                    path.starts_with(r)
                }),
            Self::Pinned { previous } => previous
                .bindings
                .iter()
                .any(|b| path.starts_with(&b.host_root)),
        }
    }
}

/// Grant a mount authority for exactly `root` (already canonical) to the
/// caller, or explain why not.
pub(crate) fn authorize_root(
    slug: &str,
    root: &Path,
    authorizer: &BindingAuthorizer<'_>,
) -> Result<MountAuthority, CommandError> {
    let refuse = |reason: String| CommandError::ProjectBindingUnauthorized {
        slug: slug.into(),
        reason,
    };
    match authorizer {
        BindingAuthorizer::LocalOwner => Ok(MountAuthority::local_invocation(root)),
        BindingAuthorizer::LaunchContext { roots } => {
            if authorizer.may_see(root) {
                let _ = roots;
                Ok(MountAuthority::local_invocation(root))
            } else {
                Err(refuse(format!(
                    "{} is outside this browser's launch contexts",
                    root.display()
                )))
            }
        }
        BindingAuthorizer::ApiPolicy { policy, git } => policy
            .validate_workdir(root, *git)
            .map_err(|e| refuse(e.to_string())),
        BindingAuthorizer::Pinned { previous } => previous
            .bindings
            .iter()
            .find(|b| b.host_root == root)
            .map(|b| b.authority.clone())
            .ok_or_else(|| {
                refuse(format!(
                    "{} was not authorized when this session was admitted",
                    root.display()
                ))
            }),
    }
}

/// The Git common directory a root's own `.git` belongs to, and whether it
/// is a submodule checkout (a pointer that is not a registered worktree).
fn git_identity(root: &Path) -> (Option<PathBuf>, bool) {
    let dot_git = root.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
        return (None, false);
    };
    if meta.is_dir() {
        return (dot_git.canonicalize().ok(), false);
    }
    if !meta.is_file() {
        return (None, false);
    }
    let Some(admin) = std::fs::read_to_string(&dot_git).ok().and_then(|text| {
        text.trim_end()
            .strip_prefix("gitdir: ")
            .map(|p| root.join(p))
    }) else {
        return (None, true);
    };
    match std::fs::read_to_string(admin.join("commondir")) {
        Ok(common) => (admin.join(common.trim_end()).canonicalize().ok(), false),
        Err(_) => (None, true),
    }
}

/// One binding root to check against the others (D17).
pub(crate) struct RootCheck<'a> {
    pub slug: &'a str,
    pub root: &'a Path,
}

/// Reject identical, nested and Git-sharing roots, and submodule checkouts.
/// Returns `(index, code, message)` for every problem.
pub(crate) fn overlap_problems(roots: &[RootCheck<'_>]) -> Vec<(usize, ProjectErrorCode, String)> {
    let mut problems = vec![];
    let identities: Vec<_> = roots.iter().map(|r| git_identity(r.root)).collect();
    for (i, a) in roots.iter().enumerate() {
        if identities[i].1 {
            problems.push((
                i,
                ProjectErrorCode::ProjectBindingSubmodule,
                format!(
                    "{} is a submodule checkout; bind the superproject or a plain directory",
                    a.root.display()
                ),
            ));
        }
        for (j, b) in roots.iter().enumerate().skip(i + 1) {
            let message = if a.root == b.root {
                Some(format!("{} and {} are the same directory", a.slug, b.slug))
            } else if a.root.starts_with(b.root) || b.root.starts_with(a.root) {
                Some(format!(
                    "{} ({}) and {} ({}) are nested",
                    a.slug,
                    a.root.display(),
                    b.slug,
                    b.root.display()
                ))
            } else if identities[i].0.is_some() && identities[i].0 == identities[j].0 {
                Some(format!(
                    "{} and {} are checkouts of the same Git repository",
                    a.slug, b.slug
                ))
            } else {
                None
            };
            if let Some(message) = message {
                problems.push((j, ProjectErrorCode::ProjectBindingOverlap, format!("{message}; keep only one of these bindings or choose separate, non-nested repositories")));
            }
        }
    }
    problems
}

/// Protected host locations: awman's config/data homes (and therefore the
/// projects folder and every context store) plus credential directories.
pub(crate) fn is_protected(root: &Path, store: &ProjectStore, env: Option<&EnvSnapshot>) -> bool {
    if let Some(env) = env {
        if crate::data::fs::launch_context_store::protected_root(root, env) {
            return true;
        }
    }
    let projects = store
        .projects_dir()
        .canonicalize()
        .unwrap_or_else(|_| store.projects_dir().to_path_buf());
    let home = projects.parent().map(Path::to_path_buf).unwrap_or(projects);
    root.starts_with(&home) || home.starts_with(root)
}

pub struct ProjectSessionBinder<'a> {
    store: &'a ProjectStore,
    git: &'a dyn GitRootResolver,
    env: Option<&'a EnvSnapshot>,
}

fn store_error(name: String, e: ProjectStoreError) -> CommandError {
    match e {
        ProjectStoreError::NotFound(_) => CommandError::ProjectNotFound { name },
        ProjectStoreError::NeedsApproval(_) => CommandError::ProjectNeedsApproval { name },
        ProjectStoreError::RevisionConflict { .. } => {
            CommandError::ProjectRevisionConflict { name }
        }
        e => CommandError::ProjectUnavailable {
            name,
            code: e.code(),
            reason: e.to_string(),
        },
    }
}

impl<'a> ProjectSessionBinder<'a> {
    pub fn new(store: &'a ProjectStore, git: &'a GitEngine) -> Self {
        Self {
            store,
            git,
            env: None,
        }
    }
    /// A binder over any Git root resolver (restore paths without an engine).
    pub fn with_resolver(store: &'a ProjectStore, git: &'a dyn GitRootResolver) -> Self {
        Self {
            store,
            git,
            env: None,
        }
    }
    /// Also refuse roots in the environment's protected locations.
    pub fn with_env(mut self, env: &'a EnvSnapshot) -> Self {
        self.env = Some(env);
        self
    }

    /// Authorize the complete binding set of `metadata` for `authorizer`.
    pub(crate) fn authorize_bindings(
        &self,
        metadata: &ProjectMetadata,
        authorizer: &BindingAuthorizer<'_>,
    ) -> Result<Vec<PinnedBinding>, CommandError> {
        let mut pinned = Vec::with_capacity(metadata.repos.len());
        for repo in &metadata.repos {
            let slug = repo.slug.as_str();
            let root = match &repo.source {
                BindingSource::Local { root } => root,
                BindingSource::Remote { .. } => {
                    return Err(CommandError::ProjectBindingUnavailable {
                        slug: slug.into(),
                        reason: "remote bindings need clone provisioning on this daemon, which is not available".into(),
                    })
                }
            };
            let canonical =
                root.canonicalize()
                    .map_err(|e| CommandError::ProjectBindingUnavailable {
                        slug: slug.into(),
                        reason: format!("{}: {e}", root.display()),
                    })?;
            if &canonical != root || !canonical.is_dir() {
                return Err(CommandError::ProjectBindingUnavailable {
                    slug: slug.into(),
                    reason: format!(
                        "{} no longer resolves to the approved directory",
                        root.display()
                    ),
                });
            }
            if is_protected(&canonical, self.store, self.env) {
                return Err(CommandError::ProjectBindingUnauthorized {
                    slug: slug.into(),
                    reason: format!(
                        "{} is a protected awman or credential location",
                        canonical.display()
                    ),
                });
            }
            let is_git = GitRootResolver::resolve(self.git, &canonical)
                .ok()
                .and_then(|r| r.canonicalize().ok())
                .is_some_and(|r| r == canonical);
            if repo.mount_scope == BindingMountScope::GitRoot && !is_git {
                return Err(CommandError::ProjectBindingUnavailable {
                    slug: slug.into(),
                    reason: format!("{} is no longer a Git root", canonical.display()),
                });
            }
            let authority = authorize_root(slug, &canonical, authorizer)?;
            pinned.push(PinnedBinding {
                id: repo.id,
                slug: repo.slug.clone(),
                mount_scope: repo.mount_scope,
                host_root: canonical,
                authority,
                is_git,
            });
        }
        let checks: Vec<_> = pinned
            .iter()
            .map(|b| RootCheck {
                slug: b.slug.as_str(),
                root: &b.host_root,
            })
            .collect();
        if let Some((i, _, message)) = overlap_problems(&checks).into_iter().next() {
            return Err(CommandError::ProjectBindingUnavailable {
                slug: pinned[i].slug.to_string(),
                reason: message,
            });
        }
        Ok(pinned)
    }

    fn ready_record(&self, id: ProjectId) -> Result<ProjectRecord, CommandError> {
        let record = self
            .store
            .find(id)
            .map_err(|e| store_error(id.to_string(), e))?;
        if record.status != ProjectStatus::Ready {
            return Err(CommandError::ProjectNeedsApproval {
                name: record.metadata.name.to_string(),
            });
        }
        Ok(record)
    }

    fn pin_from(
        &self,
        record: &ProjectRecord,
        primary: RepoBindingId,
        subdir: Option<String>,
        authorizer: &BindingAuthorizer<'_>,
    ) -> Result<ProjectPin, CommandError> {
        let name = record.metadata.name.to_string();
        ProjectMembership {
            project_id: record.metadata.id,
            primary,
            subdir: subdir.clone(),
        }
        .validate()
        .map_err(|e| CommandError::ProjectBindingUnavailable {
            slug: "subdir".into(),
            reason: e.to_string(),
        })?;
        let Some(primary_binding) = record.metadata.binding(primary) else {
            return Err(CommandError::ProjectBindingUnavailable {
                slug: primary.to_string(),
                reason: format!(
                    "project {name} no longer has this primary repository; start a new session in the project"
                ),
            });
        };
        let bindings = self.authorize_bindings(&record.metadata, authorizer)?;
        let primary_root = &bindings
            .iter()
            .find(|b| b.id == primary)
            .expect("authorized every binding")
            .host_root;
        if let Some(subdir) = &subdir {
            let dir = primary_root.join(subdir);
            let resolved =
                dir.canonicalize()
                    .map_err(|e| CommandError::ProjectBindingUnavailable {
                        slug: primary_binding.slug.to_string(),
                        reason: format!("{}: {e}", dir.display()),
                    })?;
            if !resolved.starts_with(primary_root) || !resolved.is_dir() {
                return Err(CommandError::ProjectBindingUnauthorized {
                    slug: primary_binding.slug.to_string(),
                    reason: format!("{subdir} escapes the binding"),
                });
            }
        }
        let setup_root = match record.metadata.setup_source {
            SetupSource::PrimaryRepo => SetupRoot::Repo {
                root: primary_root.clone(),
            },
            SetupSource::Project => SetupRoot::Project {
                root: record.dir.clone(),
                project_id: record.metadata.id,
                dir_name: record.dir_name.clone(),
            },
        };
        let pin = ProjectPin {
            project_id: record.metadata.id,
            name: record.metadata.name.clone(),
            dir_name: record.dir_name.clone(),
            config_revision: record.revision.clone(),
            metadata_digest: record.metadata.digest(),
            setup_source: record.metadata.setup_source,
            setup_root,
            bindings,
            primary,
            subdir,
        };
        pin.validate()
            .map_err(|e| CommandError::ProjectUnavailable {
                name,
                code: ProjectErrorCode::ProjectUnavailable,
                reason: e.to_string(),
            })?;
        Ok(pin)
    }

    /// Load the project, require `Ready`, authorize every binding now, check
    /// the primary and subdir, and build the pin.
    pub fn resolve_pin(
        &self,
        membership: &ProjectMembership,
        authorizer: &BindingAuthorizer<'_>,
    ) -> Result<(ProjectPin, ProjectRecord), CommandError> {
        let record = self.ready_record(membership.project_id)?;
        let pin = self.pin_from(
            &record,
            membership.primary,
            membership.subdir.clone(),
            authorizer,
        )?;
        Ok((pin, record))
    }

    /// `resolve_pin` + `Session::pin_project`. No-op for Default sessions.
    /// Called at the start of every invocation, before any other preflight.
    pub fn pin_for_invocation(
        &self,
        session: &mut Session,
        authorizer: &BindingAuthorizer<'_>,
    ) -> Result<(), CommandError> {
        let Some(membership) = session.project_membership().cloned() else {
            return Ok(());
        };
        let (pin, record) = self.resolve_pin(&membership, authorizer)?;
        session
            .pin_project(pin, &record)
            .map_err(|e| CommandError::ProjectUnavailable {
                name: record.metadata.name.to_string(),
                code: ProjectErrorCode::ProjectUnavailable,
                reason: e.to_string(),
            })
    }

    /// Target-side resolution of a `ProjectLaunchRef`: the stored project
    /// must exist, be Ready, use the same setup source and have exactly the
    /// pinned binding IDs.
    pub fn resolve_launch_ref(
        &self,
        launch_ref: &ProjectLaunchRef,
        authorizer: &BindingAuthorizer<'_>,
    ) -> Result<(ProjectPin, ProjectRecord), CommandError> {
        let record = match self.ready_record(launch_ref.project_id) {
            Ok(record) => record,
            Err(CommandError::ProjectNotFound { .. }) => {
                return Err(CommandError::ProjectRemoteMissing {
                    reason: format!(
                        "project {} does not exist on this daemon",
                        launch_ref.project_id
                    ),
                })
            }
            Err(e) => return Err(e),
        };
        let mut stored: Vec<_> = record.metadata.repos.iter().map(|r| r.id).collect();
        let mut requested = launch_ref.bindings.clone();
        stored.sort();
        requested.sort();
        if stored != requested || record.metadata.setup_source != launch_ref.setup_source {
            return Err(CommandError::Project(
                crate::command::error::ProjectOpErrorData {
                    code: ProjectErrorCode::ProjectRemoteMismatch,
                    message: format!(
                        "project {} on this daemon has different bindings or setup source",
                        record.metadata.name
                    ),
                },
            ));
        }
        let pin = self.pin_from(
            &record,
            launch_ref.primary,
            launch_ref.subdir.clone(),
            authorizer,
        )?;
        Ok((pin, record))
    }

    /// The membership a new tab gets: the chosen (or default) primary and a
    /// subdirectory validated against that binding's authorized scope.
    pub fn membership_for_tab(
        &self,
        project_id: ProjectId,
        primary: Option<RepoBindingId>,
        subdir: Option<String>,
        authorizer: &BindingAuthorizer<'_>,
    ) -> Result<(ProjectMembership, ProjectPin), CommandError> {
        let record = self.ready_record(project_id)?;
        let primary = primary.unwrap_or(record.metadata.primary_repo_id);
        let subdir = subdir.filter(|s| !s.is_empty() && s != ".");
        let pin = self.pin_from(&record, primary, subdir, authorizer)?;
        Ok((pin.membership(), pin))
    }
}
