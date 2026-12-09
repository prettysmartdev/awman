//! Revision-checked project catalogue. Discovery is read-only and isolates corrupt entries.
use super::{
    approval::{AuthorizedProjectAccess, ProjectAction, ProjectApprovalStore},
    lease::ProjectLeaseStore,
    *,
};
use crate::data::project::ProjectErrorCode;
use crate::data::{
    config::{
        env::EnvSnapshot,
        file::{ConfigFile, FileKind},
    },
    error::DataError,
    fs::{config_file, data_paths, hash::sha256_hex, private_files},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectRevision(String);
impl ProjectRevision {
    pub fn of_bytes(bytes: &[u8]) -> Self {
        Self(sha256_hex(bytes))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for ProjectRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectStatus {
    Ready,
    NeedsApproval,
}
#[derive(Debug, Clone)]
pub struct ProjectRecord {
    pub dir_name: ProjectDirName,
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub metadata: ProjectMetadata,
    pub settings: ConfigFile,
    pub revision: ProjectRevision,
    pub status: ProjectStatus,
}
#[derive(Debug, Clone)]
pub struct MalformedProject {
    pub dir_name: String,
    pub dir: PathBuf,
    pub error: ProjectStoreError,
}
#[derive(Debug, Clone, Default)]
pub struct ProjectDiscovery {
    pub projects: Vec<ProjectRecord>,
    pub malformed: Vec<MalformedProject>,
}
pub struct NewProject {
    pub name: ProjectName,
    pub repos: Vec<RepoBinding>,
    pub primary_repo_id: RepoBindingId,
    pub setup_source: SetupSource,
    pub default_agent: Option<String>,
}
#[derive(Debug, Clone, thiserror::Error)]
pub enum ProjectStoreError {
    /// An internal store invariant failed; nothing was written.
    #[error("project store integrity check failed: {0}; nothing was saved. Retry, and report it as an awman bug if it happens again")]
    Integrity(&'static str),
    /// Lease storage failed for a reason other than another use holding it.
    #[error("project lease storage failed: {0}; check that awman's data directory is accessible to your account, then retry")]
    Lease(#[source] std::sync::Arc<DataError>),
    #[error("project not found: {0}; it may have been renamed or deleted; run `awman project list` to see the available projects")]
    NotFound(String),
    #[error(
        "project name already exists: {0}; choose a different name or open the existing project"
    )]
    NameConflict(String),
    #[error("project directory already exists: {0}; inspect that folder before retrying, or choose a different project name")]
    DirConflict(String),
    #[error("duplicate project UUID: {0}; restore the intended project folder and move its duplicate outside the projects directory, then retry")]
    DuplicateId(ProjectId),
    #[error(transparent)]
    Validation(#[from] ProjectValidationError),
    #[error("malformed project at {path}: {reason}; repair the reported config.json field or restore a valid backup, then reopen the project")]
    Malformed { path: PathBuf, reason: String },
    #[error("unsupported project schema {found} at {path}; use an awman version that supports this schema or restore a compatible config.json backup")]
    UnsupportedSchema { path: PathBuf, found: u32 },
    #[error("project revision conflict: expected {expected}, found {actual}; reload the project, review the latest changes, then retry your edit")]
    RevisionConflict {
        expected: ProjectRevision,
        actual: ProjectRevision,
    },
    #[error("unsafe project symlink: {path}; restore the actual project directory or file at this location instead of a symbolic link, then retry")]
    SymlinkEscape { path: PathBuf },
    #[error("project I/O at {path}: {reason}; check that this location is accessible to your account and, for writes, that its disk has free space, then retry")]
    Io { path: PathBuf, reason: String },
    #[error("project needs explicit authorization: {0}; ask the local owner to review the repository bindings and setup source, then approve the project")]
    NeedsApproval(String),
    #[error("project is in use: {0}; finish its active runs, then retry")]
    InUse(String),
}
impl ProjectStoreError {
    pub fn code(&self) -> ProjectErrorCode {
        match self {
            Self::NotFound(_) => ProjectErrorCode::ProjectNotFound,
            Self::NameConflict(_) => ProjectErrorCode::ProjectNameConflict,
            Self::DirConflict(_) => ProjectErrorCode::ProjectDirConflict,
            Self::DuplicateId(_) => ProjectErrorCode::ProjectDuplicateId,
            Self::Validation(e) => e.code(),
            Self::Malformed { .. } => ProjectErrorCode::ProjectMalformed,
            Self::UnsupportedSchema { .. } => ProjectErrorCode::ProjectSchemaUnsupported,
            Self::RevisionConflict { .. } => ProjectErrorCode::ProjectRevisionConflict,
            Self::SymlinkEscape { .. } => ProjectErrorCode::ProjectSymlinkEscape,
            Self::Io { .. } => ProjectErrorCode::ProjectIo,
            Self::NeedsApproval(_) => ProjectErrorCode::ProjectNeedsApproval,
            Self::InUse(_) => ProjectErrorCode::ProjectInUse,
            Self::Integrity(_) => ProjectErrorCode::ProjectIntegrity,
            Self::Lease(_) => ProjectErrorCode::ProjectIo,
        }
    }

    /// A lease store error: contention keeps its in-use refusal, anything
    /// else is lease storage failing.
    fn from_lease(error: DataError) -> Self {
        match error {
            DataError::Project(error) => error,
            error => Self::Lease(std::sync::Arc::new(error)),
        }
    }
}
const NOT_AUTHORIZED: &str = "the authorization does not cover approving this project";
const STALE_AUTHORIZATION: &str = "the authorization no longer matches the project record";
/// A failed authorization check of the record in `dir`: a mismatch is the
/// integrity failure `mismatch`, a folder swapped for a link is a symlink
/// escape, and anything else the I/O error that stopped the check.
fn authorization_failure(
    dir: &Path,
    error: super::approval::ApprovalCheckError,
    mismatch: &'static str,
) -> ProjectStoreError {
    use super::approval::ApprovalCheckError as E;
    match error {
        E::Mismatch => ProjectStoreError::Integrity(mismatch),
        E::NotADirectory(path) => ProjectStoreError::SymlinkEscape { path },
        E::Io(error) => io(dir, error),
    }
}
fn io(path: &Path, e: impl std::fmt::Display) -> ProjectStoreError {
    ProjectStoreError::Io {
        path: path.into(),
        reason: e.to_string(),
    }
}
#[derive(Debug, Clone)]
pub struct ProjectStore {
    projects_dir: PathBuf,
    approvals: ProjectApprovalStore,
    leases: ProjectLeaseStore,
}
impl ProjectStore {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            projects_dir: data_paths::projects_dir(env)?,
            approvals: ProjectApprovalStore::from_env(env)?,
            leases: ProjectLeaseStore::from_env(env)?,
        })
    }
    pub fn projects_dir(&self) -> &Path {
        &self.projects_dir
    }
    pub fn prepare_create(&self) -> Result<(), ProjectStoreError> {
        self.approvals
            .prepare_for_mutation()
            .map_err(|e| io(self.projects_dir(), e))
    }
    pub fn project_dir(&self, name: &ProjectDirName) -> PathBuf {
        self.projects_dir.join(name.as_str())
    }
    fn real_dir(path: &Path) -> Result<(), ProjectStoreError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Ok(()),
            Ok(_) => Err(ProjectStoreError::SymlinkEscape { path: path.into() }),
            Err(e) => Err(io(path, e)),
        }
    }
    fn read_record(&self, name: &ProjectDirName) -> Result<ProjectRecord, ProjectStoreError> {
        Self::real_dir(&self.projects_dir)?;
        let dir = self.project_dir(name);
        Self::real_dir(&dir)?;
        let artifacts = dir.join(".awman");
        if std::fs::symlink_metadata(&artifacts).is_ok() {
            Self::real_dir(&artifacts)?;
        }
        let path = dir.join("config.json");
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(ProjectStoreError::SymlinkEscape { path });
        }
        let (text, _) = config_file::read_config_file_with_revision(&self.projects_dir, &path)
            .map_err(|e| io(&path, e))?
            .ok_or_else(|| ProjectStoreError::NotFound(name.to_string()))?;
        let raw: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| ProjectStoreError::Malformed {
                path: path.clone(),
                reason: e.to_string(),
            })?;
        if let Some(v) = raw
            .pointer("/project/schemaVersion")
            .and_then(serde_json::Value::as_u64)
        {
            if v != PROJECT_SCHEMA_VERSION as u64 {
                return Err(ProjectStoreError::UnsupportedSchema {
                    path,
                    found: v.min(u32::MAX as u64) as u32,
                });
            }
        }
        let settings = ConfigFile::parse(&text, FileKind::Project, &path).map_err(|e| {
            ProjectStoreError::Malformed {
                path: path.clone(),
                reason: e.to_string(),
            }
        })?;
        let metadata = settings
            .project
            .clone()
            .expect("project file validation requires metadata");
        let status = if self
            .approvals
            .matches(metadata.id, &metadata.digest(), &dir)
        {
            ProjectStatus::Ready
        } else {
            ProjectStatus::NeedsApproval
        };
        Ok(ProjectRecord {
            dir_name: name.clone(),
            dir,
            config_path: path,
            metadata,
            settings,
            revision: ProjectRevision::of_bytes(text.as_bytes()),
            status,
        })
    }
    pub fn discover(&self) -> ProjectDiscovery {
        let mut result = ProjectDiscovery::default();
        match std::fs::symlink_metadata(&self.projects_dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return result,
            Err(e) => {
                result.malformed.push(MalformedProject {
                    dir_name: String::new(),
                    dir: self.projects_dir.clone(),
                    error: io(&self.projects_dir, e),
                });
                return result;
            }
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                result.malformed.push(MalformedProject {
                    dir_name: String::new(),
                    dir: self.projects_dir.clone(),
                    error: ProjectStoreError::SymlinkEscape {
                        path: self.projects_dir.clone(),
                    },
                });
                return result;
            }
            Ok(_) => {}
        }
        let entries = match std::fs::read_dir(&self.projects_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return result,
            Err(e) => {
                result.malformed.push(MalformedProject {
                    dir_name: String::new(),
                    dir: self.projects_dir.clone(),
                    error: io(&self.projects_dir, e),
                });
                return result;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    result.malformed.push(MalformedProject {
                        dir_name: String::new(),
                        dir: self.projects_dir.clone(),
                        error: io(&self.projects_dir, e),
                    });
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            match ProjectDirName::parse(&name)
                .map_err(ProjectStoreError::from)
                .and_then(|n| self.read_record(&n))
            {
                Ok(record) => result.projects.push(record),
                Err(error) => result.malformed.push(MalformedProject {
                    dir_name: name,
                    dir: entry.path(),
                    error,
                }),
            }
        }
        let mut ids = BTreeMap::new();
        let mut names = BTreeMap::new();
        let mut ready_ids = BTreeMap::new();
        let mut ready_names = BTreeMap::new();
        for p in &result.projects {
            *ids.entry(p.metadata.id).or_insert(0) += 1;
            *names.entry(p.metadata.name.collation_key()).or_insert(0) += 1;
            if p.status == ProjectStatus::Ready {
                *ready_ids.entry(p.metadata.id).or_insert(0) += 1;
                *ready_names
                    .entry(p.metadata.name.collation_key())
                    .or_insert(0) += 1;
            }
        }
        // Even a structurally invalid copy of a known UUID makes lookup ambiguous.
        // Never grant the valid sibling simply because the duplicate failed validation.
        for malformed in &result.malformed {
            let path = malformed.dir.join("config.json");
            if let Ok(Some(text)) = config_file::read_config_file_within(&self.projects_dir, &path)
            {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(id) = value
                        .pointer("/project/id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<ProjectId>().ok())
                    {
                        *ids.entry(id).or_insert(0) += 1;
                    }
                }
            }
        }
        // A collision is resolved in favour of the one record whose approval
        // matches (security review M10): approval binds the UUID to one
        // canonical folder and identity, so an unapproved record that copies
        // another project's name or UUID cannot make that project
        // unlaunchable. With no single approved participant, every
        // participant stays ambiguous.
        let sole_ready = |p: &ProjectRecord| {
            p.status == ProjectStatus::Ready
                && ready_ids.get(&p.metadata.id).copied().unwrap_or(0) == 1
                && ready_names
                    .get(&p.metadata.name.collation_key())
                    .copied()
                    .unwrap_or(0)
                    == 1
        };
        let mut valid = Vec::new();
        for p in result.projects {
            let error = if sole_ready(&p) {
                None
            } else if ids[&p.metadata.id] > 1 {
                Some(ProjectStoreError::DuplicateId(p.metadata.id))
            } else if names[&p.metadata.name.collation_key()] > 1 {
                Some(ProjectStoreError::NameConflict(p.metadata.name.to_string()))
            } else {
                None
            };
            if let Some(error) = error {
                result.malformed.push(MalformedProject {
                    dir_name: p.dir_name.to_string(),
                    dir: p.dir,
                    error,
                });
            } else {
                valid.push(p);
            }
        }
        valid.sort_by_key(|p| p.dir_name.clone());
        result.projects = valid;
        result.malformed.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
        result
    }
    pub fn load(&self, dir: &ProjectDirName) -> Result<ProjectRecord, ProjectStoreError> {
        let discovery = self.discover();
        if let Some(p) = discovery.projects.into_iter().find(|p| &p.dir_name == dir) {
            return Ok(p);
        }
        if let Some(p) = discovery
            .malformed
            .into_iter()
            .find(|p| p.dir_name == dir.as_str())
        {
            return Err(p.error);
        }
        Err(ProjectStoreError::NotFound(dir.to_string()))
    }
    pub fn find(&self, id: ProjectId) -> Result<ProjectRecord, ProjectStoreError> {
        let discovery = self.discover();
        if let Some(p) = discovery.projects.into_iter().find(|p| p.metadata.id == id) {
            return Ok(p);
        }
        if discovery
            .malformed
            .iter()
            .any(|p| matches!(p.error, ProjectStoreError::DuplicateId(other) if other == id))
        {
            return Err(ProjectStoreError::DuplicateId(id));
        }
        Err(ProjectStoreError::NotFound(id.to_string()))
    }
    /// A display-name match wins over a directory-name match, so one
    /// project's name cannot shadow another project selected by its
    /// directory name (security review M10).
    pub fn find_by_name(&self, name: &str) -> Result<ProjectRecord, ProjectStoreError> {
        let projects = self.discover().projects;
        let wanted = name.trim().to_lowercase();
        let by_name = projects
            .iter()
            .position(|p| p.metadata.name.as_str().to_lowercase() == wanted);
        let by_dir = projects
            .iter()
            .position(|p| p.dir_name.as_str().eq_ignore_ascii_case(name.trim()));
        by_name
            .or(by_dir)
            .map(|i| projects[i].clone())
            .ok_or_else(|| ProjectStoreError::NotFound(name.into()))
    }
    fn catalogue_lock(&self) -> Result<File, ProjectStoreError> {
        private_files::create_private_dir(&self.projects_dir)
            .map_err(|e| io(&self.projects_dir, e))?;
        let locks = self.projects_dir.join(".locks");
        private_files::create_private_dir(&locks).map_err(|e| io(&locks, e))?;
        private_files::lock_private_exclusive(&locks.join("catalogue.lock"), || Ok(()))
            .map_err(|e| io(&locks, e))
    }
    fn project_lock(&self, name: &ProjectDirName) -> Result<File, ProjectStoreError> {
        let path = self
            .projects_dir
            .join(".locks")
            .join(format!("{name}.lock"));
        private_files::lock_private_exclusive(&path, || Ok(())).map_err(|e| io(&path, e))
    }
    /// Creation persists an unapproved record. Only Layer 2 can supply an authorization proof.
    pub fn create(&self, draft: NewProject) -> Result<ProjectRecord, ProjectStoreError> {
        self.create_with_setup(draft, &mut |_| Ok(()))
    }
    /// Prepare the same staged folder committed to the catalogue. Failure removes only that stage.
    pub fn create_with_setup(
        &self,
        draft: NewProject,
        prepare: &mut dyn FnMut(&Path) -> Result<(), DataError>,
    ) -> Result<ProjectRecord, ProjectStoreError> {
        let _catalogue = self.catalogue_lock()?;
        let existing = self.discover();
        if existing
            .projects
            .iter()
            .any(|p| p.metadata.name.collation_key() == draft.name.collation_key())
        {
            return Err(ProjectStoreError::NameConflict(draft.name.to_string()));
        }
        let id = ProjectId::new();
        let metadata = ProjectMetadata {
            schema_version: PROJECT_SCHEMA_VERSION,
            id,
            name: draft.name,
            repos: draft.repos,
            primary_repo_id: draft.primary_repo_id,
            setup_source: draft.setup_source,
        };
        metadata.validate()?;
        let taken = std::fs::read_dir(&self.projects_dir)
            .map_err(|e| io(&self.projects_dir, e))?
            .filter_map(Result::ok)
            .filter_map(|e| {
                ProjectDirName::parse(&e.file_name().to_string_lossy().to_ascii_lowercase()).ok()
            })
            .collect::<Vec<_>>();
        let dir_name = ProjectDirName::derive(&metadata.name, id, &taken);
        if std::fs::read_dir(&self.projects_dir)
            .map_err(|e| io(&self.projects_dir, e))?
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(dir_name.as_str())
            })
        {
            return Err(ProjectStoreError::DirConflict(dir_name.to_string()));
        }
        let stage = self.projects_dir.join(format!(".staging-{id}"));
        private_files::create_private_dir_new(&stage).map_err(|e| io(&stage, e))?;
        let result = (|| {
            let file = ConfigFile {
                project: Some(metadata.clone()),
                agents: draft.default_agent.as_ref().map(|agent| {
                    crate::data::config::agents::AgentsConfig {
                        default: Some(agent.clone()),
                        ..Default::default()
                    }
                }),
                ..Default::default()
            };
            let text = serde_json::to_string_pretty(&file).map_err(|e| io(&stage, e))?;
            config_file::write_config_file_if_revision(
                &self.projects_dir,
                &stage.join("config.json"),
                &text,
                None,
            )
            .map_err(|e| io(&stage, e))?;
            prepare(&stage).map_err(|e| io(&stage, e))?;
            let staged_path = stage.join("config.json");
            let staged = config_file::read_config_file_within(&self.projects_dir, &staged_path)
                .map_err(|e| io(&stage, e))?
                .ok_or_else(|| ProjectStoreError::NotFound("staged configuration".into()))?;
            let staged = ConfigFile::parse(&staged, FileKind::Project, &staged_path)
                .map_err(|e| io(&stage, e))?;
            if staged.project.as_ref() != Some(&metadata) {
                return Err(ProjectStoreError::Integrity(
                    "staged setup cannot replace metadata",
                ));
            }
            let final_dir = self.project_dir(&dir_name);
            std::fs::rename(&stage, &final_dir).map_err(|e| io(&stage, e))?;
            match self.read_record(&dir_name) {
                Ok(record) => Ok(record),
                Err(error) => {
                    // The folder was created by this operation. Roll it back
                    // if the post-commit read cannot confirm a valid record.
                    if let Err(cleanup) = std::fs::remove_dir_all(&final_dir) {
                        return Err(io(
                            &final_dir,
                            format!("{error}; cleanup failed: {cleanup}"),
                        ));
                    }
                    Err(error)
                }
            }
        })();
        if stage.exists() {
            let _ = std::fs::remove_dir_all(&stage);
        }
        result
    }
    /// Roll back the exact record this create call just committed when
    /// approval fails. No approval-store mutation is needed for a new UUID.
    pub(crate) fn discard_unapproved_created(
        &self,
        created: &ProjectRecord,
    ) -> Result<(), ProjectStoreError> {
        let _catalogue = self.catalogue_lock()?;
        let current = self.read_record(&created.dir_name)?;
        Self::check_revision(&current, &created.revision)?;
        if current.metadata.id != created.metadata.id || current.status == ProjectStatus::Ready {
            return Err(ProjectStoreError::Integrity(
                "created project changed before rollback",
            ));
        }
        std::fs::remove_dir_all(&current.dir).map_err(|e| io(&current.dir, e))
    }
    fn check_revision(
        record: &ProjectRecord,
        expected: &ProjectRevision,
    ) -> Result<(), ProjectStoreError> {
        if &record.revision != expected {
            return Err(ProjectStoreError::RevisionConflict {
                expected: expected.clone(),
                actual: record.revision.clone(),
            });
        }
        Ok(())
    }
    fn write(
        &self,
        record: &ProjectRecord,
        settings: &ConfigFile,
    ) -> Result<ProjectRecord, ProjectStoreError> {
        ConfigFile::from_value(settings.to_value(), FileKind::Project).map_err(|e| {
            ProjectStoreError::Malformed {
                path: record.config_path.clone(),
                reason: e.to_string(),
            }
        })?;
        let text =
            serde_json::to_string_pretty(settings).map_err(|e| io(&record.config_path, e))?;
        config_file::write_config_file_if_revision(
            &self.projects_dir,
            &record.config_path,
            &text,
            Some(record.revision.as_str()),
        )
        .map_err(|e| match e {
            DataError::RevisionConflict { .. } => ProjectStoreError::RevisionConflict {
                expected: record.revision.clone(),
                actual: self
                    .read_record(&record.dir_name)
                    .map(|r| r.revision)
                    .unwrap_or_else(|_| ProjectRevision::of_bytes(b"")),
            },
            e => io(&record.config_path, e),
        })?;
        self.read_record(&record.dir_name)
    }
    pub fn update_settings(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
        edit: &mut dyn FnMut(&mut serde_json::Value) -> Result<(), DataError>,
    ) -> Result<ProjectRecord, ProjectStoreError> {
        let _leases = self.mutation_leases(id)?;
        let _catalogue = self.catalogue_lock()?;
        let record = self.find(id)?;
        let _project = self.project_lock(&record.dir_name)?;
        Self::check_revision(&record, expected)?;
        let mut document = record.settings.to_value();
        let original = document["project"].clone();
        edit(&mut document).map_err(|e| io(&record.config_path, e))?;
        if document.get("project") != Some(&original) {
            return Err(ProjectStoreError::Integrity(
                "settings edit cannot change metadata",
            ));
        }
        let file = ConfigFile::from_value(document, FileKind::Project).map_err(|e| {
            ProjectStoreError::Malformed {
                path: record.config_path.clone(),
                reason: e.to_string(),
            }
        })?;
        self.write(&record, &file)
    }
    /// Metadata edits invalidate approval. Layer 2 must authorize the complete result afterwards.
    pub fn update_metadata(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
        edit: &mut dyn FnMut(&mut ProjectMetadata) -> Result<(), ProjectValidationError>,
    ) -> Result<ProjectRecord, ProjectStoreError> {
        let _leases = self.mutation_leases(id)?;
        let _catalogue = self.catalogue_lock()?;
        let record = self.find(id)?;
        let _project = self.project_lock(&record.dir_name)?;
        Self::check_revision(&record, expected)?;
        if record.status != ProjectStatus::Ready {
            return Err(ProjectStoreError::NeedsApproval(
                record.metadata.name.to_string(),
            ));
        }
        let mut file = record.settings.clone();
        let metadata = file.project.as_mut().expect("metadata");
        edit(metadata)?;
        metadata.validate()?;
        if metadata.id != id {
            return Err(ProjectStoreError::DuplicateId(metadata.id));
        }
        if self.discover().projects.iter().any(|p| {
            p.metadata.id != id && p.metadata.name.collation_key() == metadata.name.collation_key()
        }) {
            return Err(ProjectStoreError::NameConflict(metadata.name.to_string()));
        }
        self.write(&record, &file)
    }
    pub fn approve_authorized(
        &self,
        access: &AuthorizedProjectAccess,
    ) -> Result<ProjectRecord, ProjectStoreError> {
        access
            .require(access.project_id(), ProjectAction::Approve)
            .map_err(|e| authorization_failure(&self.projects_dir, e, NOT_AUTHORIZED))?;
        let id = access.project_id();
        let _leases = self.mutation_leases(id)?;
        let _catalogue = self.catalogue_lock()?;
        let record = self.find(id)?;
        let _project = self.project_lock(&record.dir_name)?;
        Self::check_revision(&record, access.revision())?;
        access
            .verify_record(&record)
            .map_err(|e| authorization_failure(&record.dir, e, STALE_AUTHORIZATION))?;
        if record.metadata.digest() != access.metadata_digest() {
            return Err(ProjectStoreError::Integrity(STALE_AUTHORIZATION));
        }
        self.approvals
            .record_authorized(access, &record.dir)
            .map_err(|e| io(&record.dir, e))?;
        let fresh = self.find(id)?;
        Self::check_revision(&fresh, access.revision())?;
        Ok(fresh)
    }
    /// The lifecycle use and setup mutation leases every metadata or
    /// settings write holds, taken in that order.
    fn mutation_leases(
        &self,
        id: ProjectId,
    ) -> Result<(super::lease::ProjectUseLease, std::fs::File), ProjectStoreError> {
        let lifecycle = self
            .leases
            .acquire_use(id)
            .map_err(ProjectStoreError::from_lease)?;
        let setup = self
            .leases
            .acquire_mutation(id)
            .map_err(ProjectStoreError::from_lease)?;
        Ok((lifecycle, setup))
    }
    /// The lifecycle lease store (read-only use: outstanding markers for the
    /// action projection and editor preview).
    pub fn leases(&self) -> &ProjectLeaseStore {
        &self.leases
    }

    /// WI 0118 batch save: write one complete project file (metadata and
    /// ordinary settings) against `expected` and record its approval, or
    /// change nothing.
    ///
    /// Locks and leases are taken in the existing order (lifecycle use,
    /// setup mutation, catalogue, project, approval). The base must be
    /// approved: a save never approves an unapproved base. `authorize` is
    /// Layer 2's re-authorization of the exact record just written; when it
    /// or the approval write fails, the original bytes are restored so the
    /// file and the approval record stay as they were.
    pub fn save_candidate(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
        file: &ConfigFile,
        authorize: &mut dyn FnMut(
            &ProjectRecord,
        ) -> Result<AuthorizedProjectAccess, ProjectStoreError>,
    ) -> Result<ProjectRecord, ProjectStoreError> {
        let _leases = self.mutation_leases(id)?;
        let _catalogue = self.catalogue_lock()?;
        let record = self.find(id)?;
        let _project = self.project_lock(&record.dir_name)?;
        Self::check_revision(&record, expected)?;
        if record.status != ProjectStatus::Ready {
            return Err(ProjectStoreError::NeedsApproval(
                record.metadata.name.to_string(),
            ));
        }
        let metadata = file
            .project
            .as_ref()
            .ok_or_else(|| ProjectStoreError::Malformed {
                path: record.config_path.clone(),
                reason: "a project file needs its project section".into(),
            })?;
        metadata.validate()?;
        if metadata.id != id {
            return Err(ProjectStoreError::DuplicateId(metadata.id));
        }
        if self.discover().projects.iter().any(|p| {
            p.metadata.id != id && p.metadata.name.collation_key() == metadata.name.collation_key()
        }) {
            return Err(ProjectStoreError::NameConflict(metadata.name.to_string()));
        }
        let (original, _) =
            config_file::read_config_file_with_revision(&self.projects_dir, &record.config_path)
                .map_err(|e| io(&record.config_path, e))?
                .ok_or_else(|| ProjectStoreError::NotFound(record.dir_name.to_string()))?;
        if ProjectRevision::of_bytes(original.as_bytes()) != record.revision {
            return Err(ProjectStoreError::RevisionConflict {
                expected: expected.clone(),
                actual: ProjectRevision::of_bytes(original.as_bytes()),
            });
        }
        // Authorize the exact in-memory candidate before anything becomes
        // visible: a concurrent reader sees either the original file or a
        // fully authorized candidate, never one whose authorization is still
        // pending.
        ConfigFile::from_value(file.to_value(), FileKind::Project).map_err(|e| {
            ProjectStoreError::Malformed {
                path: record.config_path.clone(),
                reason: e.to_string(),
            }
        })?;
        let text = serde_json::to_string_pretty(file).map_err(|e| io(&record.config_path, e))?;
        let candidate = ProjectRecord {
            dir_name: record.dir_name.clone(),
            dir: record.dir.clone(),
            config_path: record.config_path.clone(),
            metadata: metadata.clone(),
            settings: file.clone(),
            revision: ProjectRevision::of_bytes(text.as_bytes()),
            status: ProjectStatus::Ready,
        };
        let access = authorize(&candidate)?;
        access
            .require(id, ProjectAction::Approve)
            .map_err(|e| authorization_failure(&candidate.dir, e, NOT_AUTHORIZED))?;
        access
            .verify_record(&candidate)
            .map_err(|e| authorization_failure(&candidate.dir, e, STALE_AUTHORIZATION))?;
        // An ordinary-settings-only change keeps the approved metadata, so
        // its approval record is not rewritten.
        let metadata_changed = metadata.digest() != record.metadata.digest();
        if metadata_changed {
            // Refuse an unusable approval store before publishing anything.
            self.approvals
                .prepare_for_mutation()
                .map_err(|e| io(&record.dir, e))?;
        }
        // One atomic rename publishes the authorized candidate. If the
        // process stops before the approval below is recorded, the changed
        // metadata is merely unapproved (NeedsApproval): fail closed, and the
        // owner's approval review shows the exact change.
        config_file::write_config_file_if_revision(
            &self.projects_dir,
            &record.config_path,
            &text,
            Some(record.revision.as_str()),
        )
        .map_err(|e| match e {
            DataError::RevisionConflict { .. } => ProjectStoreError::RevisionConflict {
                expected: expected.clone(),
                actual: self
                    .read_record(&record.dir_name)
                    .map(|r| r.revision)
                    .unwrap_or_else(|_| ProjectRevision::of_bytes(b"")),
            },
            e => io(&record.config_path, e),
        })?;
        if metadata_changed {
            if let Err(error) = self.approvals.record_authorized(&access, &record.dir) {
                // Put the exact original bytes back so the file, its revision
                // and the approval record are what they were before the save.
                if let Err(restore) = config_file::write_config_file_if_revision(
                    &self.projects_dir,
                    &record.config_path,
                    &original,
                    Some(candidate.revision.as_str()),
                ) {
                    return Err(io(
                        &record.config_path,
                        format!("{error}; restoring the previous project file failed: {restore}"),
                    ));
                }
                return Err(io(&record.dir, error));
            }
        }
        self.find(id)
    }

    pub fn delete(
        &self,
        id: ProjectId,
        expected: &ProjectRevision,
    ) -> Result<(), ProjectStoreError> {
        // Idle sessions hold the lifecycle lease too, so deletion names them.
        let in_delete = |error| match ProjectStoreError::from_lease(error) {
            ProjectStoreError::InUse(reason) => ProjectStoreError::InUse(format!(
                "{reason}; deletion also needs all of its sessions closed, idle ones too"
            )),
            error => error,
        };
        let _lifecycle = self.leases.acquire_delete(id).map_err(in_delete)?;
        let _setup = self.leases.acquire_mutation(id).map_err(in_delete)?;
        let _catalogue = self.catalogue_lock()?;
        let record = self.find(id)?;
        let _project = self.project_lock(&record.dir_name)?;
        Self::check_revision(&record, expected)?;
        // Refuse an unsafe approval store before hiding the visible record.
        self.approvals
            .prepare_for_mutation()
            .map_err(|e| io(&record.dir, e))?;
        // Only rename the exact catalogue entry. Never follow or remove a bound repository/context.
        let tombstone = self
            .projects_dir
            .join(format!(".deleted-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&record.dir, &tombstone).map_err(|e| io(&record.dir, e))?;
        if let Err(error) = self.approvals.remove(id) {
            return match std::fs::rename(&tombstone, &record.dir) {
                Ok(()) => Err(io(&record.dir, error)),
                Err(restore) => Err(io(
                    &tombstone,
                    format!(
                        "approval cleanup failed: {error}; restoring project failed: {restore}"
                    ),
                )),
            };
        }
        std::fs::remove_dir_all(&tombstone).map_err(|e| io(&tombstone, e))
    }
}
