use super::{ProjectId, ProjectName, RepoBindingId, RepoSlug};
use crate::data::project::ProjectErrorCode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Component, PathBuf};

pub const PROJECT_SCHEMA_VERSION: u32 = 1;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectMetadata {
    pub schema_version: u32,
    pub id: ProjectId,
    pub name: ProjectName,
    pub repos: Vec<RepoBinding>,
    pub primary_repo_id: RepoBindingId,
    #[serde(default)]
    pub setup_source: SetupSource,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepoBinding {
    pub id: RepoBindingId,
    pub slug: RepoSlug,
    pub source: BindingSource,
    #[serde(default)]
    pub mount_scope: BindingMountScope,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum BindingSource {
    Local {
        root: PathBuf,
    },
    Remote {
        #[serde(rename = "repoUrl")]
        repo_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BindingMountScope {
    #[default]
    GitRoot,
    Directory,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SetupSource {
    #[default]
    PrimaryRepo,
    Project,
}
impl SetupSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PrimaryRepo => "primaryRepo",
            Self::Project => "project",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectValidationError {
    #[error("project name is empty; enter a name for the project")]
    NameEmpty,
    #[error("project name exceeds 64 characters; shorten it to 64 characters or fewer")]
    NameTooLong,
    #[error("project name contains a control or formatting character; retype it without hidden characters or line breaks")]
    NameControlCharacter,
    #[error("Default is a reserved project name; choose a different name")]
    NameReserved,
    #[error("invalid project directory name: {0}; use 1–63 lowercase letters, digits or hyphens, starting with a letter or digit")]
    DirNameInvalid(String),
    #[error("invalid repository slug: {0}; use 1–63 lowercase letters, digits, hyphens, dots or underscores, starting with a letter or digit; consecutive dots are not allowed")]
    SlugInvalid(String),
    #[error(
        "duplicate repository slug: {0}; give each repository a different slug (ignoring case)"
    )]
    SlugDuplicate(String),
    #[error("duplicate binding ID: {0}; remove the duplicate repository entry and add it again if needed")]
    BindingIdDuplicate(RepoBindingId),
    #[error(
        "project requires at least one repository or working directory; add one before saving"
    )]
    NoBindings,
    #[error("primary binding {0} is not in the project; choose one of the remaining repositories as primary")]
    PrimaryNotInProject(RepoBindingId),
    #[error("root must be an absolute normalized path: {0}; enter the full directory path without . or .. components")]
    RootNotAbsolute(PathBuf),
    #[error("repository roots overlap: {a}, {b}; keep one binding or choose separate directories that are not inside each other")]
    RootOverlap { a: String, b: String },
    #[error("invalid remote URL: {0}; check the repository URL, or clone it locally and bind the checkout directory")]
    RemoteUrlInvalid(String),
    #[error("unsupported project schema version: {0}; use an awman version that supports this project, or restore a compatible config.json backup")]
    UnsupportedSchema(u32),
}
impl ProjectValidationError {
    pub fn code(&self) -> ProjectErrorCode {
        match self {
            Self::NameEmpty => ProjectErrorCode::ProjectNameEmpty,
            Self::NameTooLong => ProjectErrorCode::ProjectNameTooLong,
            Self::NameControlCharacter => ProjectErrorCode::ProjectNameControlCharacter,
            Self::NameReserved => ProjectErrorCode::ProjectNameReserved,
            Self::DirNameInvalid(_) => ProjectErrorCode::ProjectDirNameInvalid,
            Self::SlugInvalid(_) => ProjectErrorCode::ProjectSlugInvalid,
            Self::SlugDuplicate(_) => ProjectErrorCode::ProjectSlugDuplicate,
            Self::BindingIdDuplicate(_) => ProjectErrorCode::ProjectBindingIdDuplicate,
            Self::NoBindings => ProjectErrorCode::ProjectNoBindings,
            Self::PrimaryNotInProject(_) => ProjectErrorCode::ProjectPrimaryNotInProject,
            Self::RootNotAbsolute(_) => ProjectErrorCode::ProjectRootNotAbsolute,
            Self::RootOverlap { .. } => ProjectErrorCode::ProjectBindingOverlap,
            Self::RemoteUrlInvalid(_) => ProjectErrorCode::ProjectRemoteUrlInvalid,
            Self::UnsupportedSchema(_) => ProjectErrorCode::ProjectSchemaUnsupported,
        }
    }
}
impl ProjectMetadata {
    pub fn validate(&self) -> Result<(), ProjectValidationError> {
        use ProjectValidationError::*;
        if self.schema_version != PROJECT_SCHEMA_VERSION {
            return Err(UnsupportedSchema(self.schema_version));
        }
        if self.repos.is_empty() {
            return Err(NoBindings);
        }
        let mut ids = BTreeSet::new();
        let mut slugs = BTreeSet::new();
        let mut roots: Vec<&PathBuf> = vec![];
        for repo in &self.repos {
            if !ids.insert(repo.id) {
                return Err(BindingIdDuplicate(repo.id));
            }
            if !slugs.insert(repo.slug.as_str().to_lowercase()) {
                return Err(SlugDuplicate(repo.slug.to_string()));
            }
            match &repo.source {
                BindingSource::Local { root } => {
                    if !root.is_absolute()
                        || root.components().any(|c| {
                            !matches!(
                                c,
                                Component::RootDir | Component::Prefix(_) | Component::Normal(_)
                            )
                        })
                        || root
                            .to_string_lossy()
                            .chars()
                            .any(super::id::unsafe_character)
                    {
                        return Err(RootNotAbsolute(root.clone()));
                    }
                    for other in &roots {
                        if root.starts_with(other) || other.starts_with(root) {
                            return Err(RootOverlap {
                                a: other.display().to_string(),
                                b: root.display().to_string(),
                            });
                        }
                    }
                    roots.push(root);
                }
                BindingSource::Remote { repo_url, branch } => {
                    let valid = reqwest::Url::parse(repo_url).is_ok_and(|u| {
                        matches!(u.scheme(), "https" | "ssh")
                            && u.host_str().is_some()
                            && u.username().is_empty()
                            && u.password().is_none()
                            && u.query().is_none()
                            && u.fragment().is_none()
                    });
                    if !valid
                        || branch
                            .as_ref()
                            .is_some_and(|s| s.chars().any(super::id::unsafe_character))
                    {
                        return Err(RemoteUrlInvalid(
                            "remote URL must use https/ssh without credentials, query or fragment"
                                .into(),
                        ));
                    }
                }
            }
        }
        if !ids.contains(&self.primary_repo_id) {
            return Err(PrimaryNotInProject(self.primary_repo_id));
        }
        Ok(())
    }
    pub fn binding(&self, id: RepoBindingId) -> Option<&RepoBinding> {
        self.repos.iter().find(|r| r.id == id)
    }
    pub fn binding_by_slug(&self, slug: &str) -> Option<&RepoBinding> {
        self.repos
            .iter()
            .find(|r| r.slug.as_str().eq_ignore_ascii_case(slug))
    }
    pub fn primary(&self) -> &RepoBinding {
        self.binding(self.primary_repo_id)
            .expect("validated project primary")
    }
    /// The canonical serialization that approval binds (WI 0118): the bytes
    /// [`Self::digest`] hashes and the bytes the private approval record
    /// keeps as its baseline. Object keys are sorted and there is no
    /// insignificant whitespace.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        serde_json::to_string(&serde_json::to_value(self).expect("metadata serializes"))
            .expect("JSON serializes")
            .into_bytes()
    }
    pub fn digest(&self) -> String {
        crate::data::fs::hash::sha256_hex(self.canonical_bytes())
    }
}
