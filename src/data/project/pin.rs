use super::*;
use crate::data::{error::DataError, mount_authority::MountAuthority};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectMembership {
    pub project_id: ProjectId,
    pub primary: RepoBindingId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
}
impl ProjectMembership {
    pub fn validate(&self) -> Result<(), DataError> {
        if let Some(subdir) = &self.subdir {
            let path = Path::new(subdir);
            if subdir.is_empty()
                || path.is_absolute()
                || path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
                || subdir.chars().any(super::id::unsafe_character)
                || subdir.contains('\\')
            {
                return Err(DataError::Other(
                    "project subdir must be a normal relative path".into(),
                ));
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedBinding {
    pub id: RepoBindingId,
    pub slug: RepoSlug,
    pub mount_scope: BindingMountScope,
    pub host_root: PathBuf,
    pub authority: MountAuthority,
    pub is_git: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPin {
    pub project_id: ProjectId,
    pub name: ProjectName,
    pub dir_name: ProjectDirName,
    pub config_revision: ProjectRevision,
    pub metadata_digest: String,
    pub setup_source: SetupSource,
    pub setup_root: SetupRoot,
    pub bindings: Vec<PinnedBinding>,
    pub primary: RepoBindingId,
    pub subdir: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedPin {
    version: u32,
    project_id: ProjectId,
    name: ProjectName,
    dir_name: ProjectDirName,
    config_revision: ProjectRevision,
    metadata_digest: String,
    setup_source: SetupSource,
    setup_root: SetupRoot,
    bindings: Vec<PersistedBinding>,
    primary: RepoBindingId,
    subdir: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedBinding {
    id: RepoBindingId,
    slug: RepoSlug,
    mount_scope: BindingMountScope,
    host_root: PathBuf,
    authority: String,
    is_git: bool,
}
impl ProjectPin {
    /// Every pinned binding root plus the selected setup root (M2).
    pub fn host_roots(&self) -> Vec<std::path::PathBuf> {
        let mut roots: Vec<_> = self.bindings.iter().map(|b| b.host_root.clone()).collect();
        roots.push(self.setup_root.path().to_path_buf());
        roots
    }
    pub fn membership(&self) -> ProjectMembership {
        ProjectMembership {
            project_id: self.project_id,
            primary: self.primary,
            subdir: self.subdir.clone(),
        }
    }
    pub fn binding(&self, id: RepoBindingId) -> Option<&PinnedBinding> {
        self.bindings.iter().find(|b| b.id == id)
    }
    pub fn primary_binding(&self) -> &PinnedBinding {
        self.binding(self.primary).expect("validated pin primary")
    }
    pub fn binding_set_digest(&self) -> String {
        crate::data::fs::hash::sha256_hex(
            serde_json::to_vec(&(
                self.project_id,
                self.bindings
                    .iter()
                    .map(|b| (b.id, &b.slug, &b.host_root))
                    .collect::<Vec<_>>(),
            ))
            .expect("binding set serializes"),
        )
    }
    pub fn launch_ref(&self, admission_token: String) -> ProjectLaunchRef {
        ProjectLaunchRef {
            admission_token: Some(admission_token),
            project_id: self.project_id,
            primary: self.primary,
            subdir: self.subdir.clone(),
            bindings: self.bindings.iter().map(|b| b.id).collect(),
            setup_source: self.setup_source,
        }
    }
    pub fn validate(&self) -> Result<(), DataError> {
        self.membership().validate()?;
        if self.setup_source != self.setup_root.source() {
            return Err(DataError::Other("project pin setup source mismatch".into()));
        }
        if let SetupRoot::Project {
            project_id,
            dir_name,
            ..
        } = &self.setup_root
        {
            if *project_id != self.project_id || dir_name != &self.dir_name {
                return Err(DataError::Other("project setup identity mismatch".into()));
            }
        }
        let metadata = ProjectMetadata {
            schema_version: PROJECT_SCHEMA_VERSION,
            id: self.project_id,
            name: self.name.clone(),
            repos: self
                .bindings
                .iter()
                .map(|b| RepoBinding {
                    id: b.id,
                    slug: b.slug.clone(),
                    source: BindingSource::Local {
                        root: b.host_root.clone(),
                    },
                    mount_scope: b.mount_scope,
                })
                .collect(),
            primary_repo_id: self.primary,
            setup_source: self.setup_source,
        };
        metadata
            .validate()
            .map_err(|e| DataError::Other(e.to_string()))?;
        for b in &self.bindings {
            if b.authority.root() != b.host_root {
                return Err(DataError::Other(
                    "binding authority does not match its root".into(),
                ));
            }
        }
        Ok(())
    }
    pub fn to_persisted(&self) -> String {
        serde_json::to_string(&PersistedPin {
            version: 1,
            project_id: self.project_id,
            name: self.name.clone(),
            dir_name: self.dir_name.clone(),
            config_revision: self.config_revision.clone(),
            metadata_digest: self.metadata_digest.clone(),
            setup_source: self.setup_source,
            setup_root: self.setup_root.clone(),
            bindings: self
                .bindings
                .iter()
                .map(|b| PersistedBinding {
                    id: b.id,
                    slug: b.slug.clone(),
                    mount_scope: b.mount_scope,
                    host_root: b.host_root.clone(),
                    authority: b.authority.to_persisted(),
                    is_git: b.is_git,
                })
                .collect(),
            primary: self.primary,
            subdir: self.subdir.clone(),
        })
        .expect("pin serializes")
    }
    /// Decoding carries no new grant: command admission must reverify source identities and policy.
    pub fn from_persisted(text: &str) -> Result<Self, DataError> {
        let p: PersistedPin = serde_json::from_str(text)
            .map_err(|e| DataError::Other(format!("invalid project pin: {e}")))?;
        if p.version != 1 {
            return Err(DataError::Other("unsupported project pin version".into()));
        }
        let bindings = p
            .bindings
            .into_iter()
            .map(|b| {
                Ok(PinnedBinding {
                    id: b.id,
                    slug: b.slug,
                    mount_scope: b.mount_scope,
                    host_root: b.host_root,
                    authority: MountAuthority::from_persisted(&b.authority)
                        .map_err(|e| DataError::Other(e.to_string()))?,
                    is_git: b.is_git,
                })
            })
            .collect::<Result<Vec<_>, DataError>>()?;
        let pin = Self {
            project_id: p.project_id,
            name: p.name,
            dir_name: p.dir_name,
            config_revision: p.config_revision,
            metadata_digest: p.metadata_digest,
            setup_source: p.setup_source,
            setup_root: p.setup_root,
            bindings,
            primary: p.primary,
            subdir: p.subdir,
        };
        pin.validate()?;
        Ok(pin)
    }
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct ProjectLaunchRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_token: Option<String>,
    pub project_id: ProjectId,
    pub primary: RepoBindingId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    pub bindings: Vec<RepoBindingId>,
    pub setup_source: SetupSource,
}
/// The admission token is bearer material: it is carried on the wire but never
/// formatted, so an embedding request type cannot leak it through `Debug`.
impl std::fmt::Debug for ProjectLaunchRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectLaunchRef")
            .field(
                "admission_token",
                &self.admission_token.as_ref().map(|_| "<redacted>"),
            )
            .field("project_id", &self.project_id)
            .field("primary", &self.primary)
            .field("subdir", &self.subdir)
            .field("bindings", &self.bindings)
            .field("setup_source", &self.setup_source)
            .finish()
    }
}
