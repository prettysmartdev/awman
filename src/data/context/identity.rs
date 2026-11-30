//! Repository context identities frozen at admission of a named-project
//! invocation, in the string form `ProjectRunSnapshot` stores.
//!
//! An inferred repository context follows the repository's Git `origin`. A
//! retry or generated step must not follow a later change of it, so the
//! directory chosen at admission is recorded relative to the context root.
use crate::data::{
    error::DataError,
    fs::context_dirs::{validate_context_path, ContextDirResolver},
    project::RepoBindingId,
};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

const KEY_PREFIX: &str = "repo:";

/// `binding → repository context directory` for one admitted invocation.
/// Values are relative to `<awman home>/context` and always below `repo/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoContextIdentities(BTreeMap<RepoBindingId, String>);

impl RepoContextIdentities {
    /// Record the directory chosen for `binding`. Refuses anything that is not
    /// a plain path below the repository context root.
    pub fn insert(
        &mut self,
        resolver: &ContextDirResolver,
        binding: RepoBindingId,
        dir: &Path,
    ) -> Result<(), DataError> {
        validate_context_path(resolver.awman_home(), dir)?;
        let relative = dir
            .strip_prefix(resolver.awman_home().join("context"))
            .ok()
            .and_then(|relative| {
                relative
                    .components()
                    .map(|part| part.as_os_str().to_str())
                    .collect::<Option<Vec<_>>>()
            })
            .map(|parts| parts.join("/"))
            .filter(|relative| is_repo_relative(relative))
            .ok_or_else(|| DataError::InvalidPath {
                path: dir.into(),
                reason: "repository context identity must be below the repository context root"
                    .into(),
            })?;
        self.0.insert(binding, relative);
        Ok(())
    }

    /// The frozen directory of `binding`, revalidated against `resolver`.
    pub fn dir(
        &self,
        resolver: &ContextDirResolver,
        binding: RepoBindingId,
    ) -> Result<Option<PathBuf>, DataError> {
        let Some(relative) = self.0.get(&binding) else {
            return Ok(None);
        };
        let mut dir = resolver.awman_home().join("context");
        dir.extend(relative.split('/'));
        validate_context_path(resolver.awman_home(), &dir)?;
        Ok(Some(dir))
    }

    /// The form `ProjectRunSnapshot::new` takes.
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.0
            .iter()
            .map(|(binding, dir)| (format!("{KEY_PREFIX}{binding}"), dir.clone()))
            .collect()
    }

    /// Decode a stored map. An unknown key or an unsafe value is refused:
    /// recovery never falls back to inferring an identity again.
    pub fn from_map(map: &BTreeMap<String, String>) -> Result<Self, DataError> {
        let mut identities = BTreeMap::new();
        for (key, relative) in map {
            let binding = key
                .strip_prefix(KEY_PREFIX)
                .and_then(|id| id.parse::<RepoBindingId>().ok())
                .filter(|_| is_repo_relative(relative))
                .ok_or_else(|| {
                    DataError::Other("invalid frozen repository context identity".into())
                })?;
            identities.insert(binding, relative.clone());
        }
        Ok(Self(identities))
    }
}

fn is_repo_relative(relative: &str) -> bool {
    let mut parts = relative.split('/');
    parts.next() == Some("repo")
        && parts.clone().next().is_some()
        && parts.all(|part| {
            !part.contains('\\')
                && matches!(
                    Path::new(part).components().collect::<Vec<_>>().as_slice(),
                    [Component::Normal(name)] if *name == part
                )
        })
}
