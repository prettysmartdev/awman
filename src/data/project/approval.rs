//! Approval is private authority; editable project metadata never grants access by itself.
use super::{ProjectId, ProjectRevision};
use crate::data::{
    config::env::EnvSnapshot,
    error::DataError,
    fs::{data_paths, private_files},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectAction {
    Inspect,
    Launch,
    Edit,
    Approve,
    ContextRead,
    ContextWrite,
    Delete,
}
#[derive(Debug, Clone)]
pub struct AuthorizedProjectAccess {
    project_id: ProjectId,
    principal: String,
    action: ProjectAction,
    metadata_digest: String,
    revision: ProjectRevision,
    folder: PathBuf,
    folder_identity: String,
}
impl AuthorizedProjectAccess {
    /// Layer 2 must validate visibility, observer role and the entire binding set first.
    pub(crate) fn checked(
        record: &super::ProjectRecord,
        principal: String,
        action: ProjectAction,
    ) -> Result<Self, DataError> {
        if principal.trim().is_empty() {
            return Err(DataError::Other(
                "project authorization principal is empty".into(),
            ));
        }
        Ok(Self {
            project_id: record.metadata.id,
            principal,
            action,
            metadata_digest: record.metadata.digest(),
            revision: record.revision.clone(),
            folder: record
                .dir
                .canonicalize()
                .map_err(|e| DataError::io(&record.dir, e))?,
            folder_identity: folder_identity(&record.dir)?,
        })
    }
    pub fn project_id(&self) -> ProjectId {
        self.project_id
    }
    pub fn principal(&self) -> &str {
        &self.principal
    }
    pub fn action(&self) -> ProjectAction {
        self.action
    }
    pub fn metadata_digest(&self) -> &str {
        &self.metadata_digest
    }
    pub fn revision(&self) -> &ProjectRevision {
        &self.revision
    }
    pub fn verify_record(&self, record: &super::ProjectRecord) -> Result<(), DataError> {
        if record.metadata.id != self.project_id
            || record.revision != self.revision
            || record.metadata.digest() != self.metadata_digest
            || record
                .dir
                .canonicalize()
                .map_err(|e| DataError::io(&record.dir, e))?
                != self.folder
            || folder_identity(&record.dir)? != self.folder_identity
        {
            return Err(DataError::Other(
                "project authorization no longer matches its source record".into(),
            ));
        }
        Ok(())
    }
    pub fn require(&self, id: ProjectId, action: ProjectAction) -> Result<(), DataError> {
        if self.project_id != id || self.action != action {
            return Err(DataError::Other("project action is not authorized".into()));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Approval {
    digest: String,
    folder: PathBuf,
    identity: String,
    principal: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Approvals {
    version: u32,
    records: BTreeMap<ProjectId, Approval>,
}
impl Default for Approvals {
    fn default() -> Self {
        Self {
            version: 1,
            records: BTreeMap::new(),
        }
    }
}
#[derive(Debug, Clone)]
pub struct ProjectApprovalStore {
    path: PathBuf,
}
impl ProjectApprovalStore {
    pub fn from_env(env: &EnvSnapshot) -> Result<Self, DataError> {
        Ok(Self {
            path: data_paths::data_home(env)?.join("project-approvals.json"),
        })
    }
    /// Check the authority store before a project folder is committed.
    pub fn prepare_for_mutation(&self) -> Result<(), DataError> {
        let home = self.path.parent().expect("approval parent");
        #[cfg(unix)]
        private_files::ensure_private_owned_home(home)?;
        #[cfg(not(unix))]
        private_files::create_private_dir(home)?;
        let _lock =
            private_files::lock_private_exclusive(&self.path.with_extension("lock"), || Ok(()))?;
        self.load().map(|_| ())
    }
    fn load(&self) -> Result<Approvals, DataError> {
        let records: Approvals = private_files::read_private_json(&self.path)?.unwrap_or_default();
        if records.version != 1 {
            return Err(DataError::Other(
                "unsupported project approvals version".into(),
            ));
        }
        Ok(records)
    }
    pub fn approved_digest(&self, id: ProjectId) -> Result<Option<String>, DataError> {
        Ok(self.load()?.records.get(&id).map(|r| r.digest.clone()))
    }
    pub(crate) fn matches(&self, id: ProjectId, digest: &str, folder: &Path) -> bool {
        self.load()
            .ok()
            .and_then(|r| r.records.get(&id).cloned())
            .is_some_and(|a| {
                a.digest == digest
                    && folder.canonicalize().ok().as_ref() == Some(&a.folder)
                    && folder_identity(folder).ok().as_ref() == Some(&a.identity)
            })
    }
    pub(crate) fn record_authorized(
        &self,
        access: &AuthorizedProjectAccess,
        folder: &Path,
    ) -> Result<(), DataError> {
        if folder
            .canonicalize()
            .map_err(|e| DataError::io(folder, e))?
            != access.folder
            || folder_identity(folder)? != access.folder_identity
        {
            return Err(DataError::Other(
                "project approval source identity changed".into(),
            ));
        }
        let parent = self.path.parent().expect("approval parent");
        private_files::create_private_dir(parent)?;
        let _lock =
            private_files::lock_private_exclusive(&self.path.with_extension("lock"), || Ok(()))?;
        let mut data = self.load()?;
        data.records.insert(
            access.project_id,
            Approval {
                digest: access.metadata_digest.clone(),
                folder: folder
                    .canonicalize()
                    .map_err(|e| DataError::io(folder, e))?,
                identity: folder_identity(folder)?,
                principal: access.principal.clone(),
            },
        );
        private_files::write_private_json_atomic(&self.path, &data, || Ok(()))
    }
    pub fn remove(&self, id: ProjectId) -> Result<(), DataError> {
        private_files::create_private_dir(self.path.parent().expect("approval parent"))?;
        let _lock =
            private_files::lock_private_exclusive(&self.path.with_extension("lock"), || Ok(()))?;
        let mut data = self.load()?;
        data.records.remove(&id);
        private_files::write_private_json_atomic(&self.path, &data, || Ok(()))
    }
}
pub(crate) fn folder_identity(path: &Path) -> Result<String, DataError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| DataError::io(path, e))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(DataError::Other(
            "project folder must be a real directory".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!("{}:{}", meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        crate::data::fs::private_files::directory_identity(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(DataError::Other(
            "project folder identity is unavailable on this platform".into(),
        ))
    }
}
