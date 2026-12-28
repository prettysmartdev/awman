//! The snapshot methods that this awman has, and all of them as one store. An
//! ID names the method that made it, so a snapshot is restored and removed
//! with that one, whichever is used for new ones.

use std::fmt;
use std::sync::Arc;

use super::remote_push::RemotePushGit;
use super::snapshot::{GitRefs, SnapshotMethod, SnapshotRemoval};
use super::transport::{HostGitTransport, TransportGuard};
use super::{GitEngine, GitFrontend};
use crate::data::workspace_snapshot::{
    SnapshotId, SnapshotIdError, SnapshotKey, SnapshotMethodName, GIT_REFS,
};
use crate::engine::error::EngineError;

type Result<T> = std::result::Result<T, EngineError>;

/// Makes the method for the repository that `git-refs` would use.
type Factory = Arc<dyn Fn(&GitRefs) -> Arc<dyn SnapshotMethod> + Send + Sync>;

/// `git-refs`, and any that the engine's host adds.
#[derive(Clone, Default)]
pub struct SnapshotMethods {
    /// By what their IDs begin with: `<method>.<version>`.
    others: Vec<(String, Factory)>,
    for_new: Option<String>,
}

impl fmt::Debug for SnapshotMethods {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.prefixes()).finish()
    }
}

impl SnapshotMethods {
    pub fn with(
        mut self,
        prefix: &str,
        make: impl Fn(&GitRefs) -> Arc<dyn SnapshotMethod> + Send + Sync + 'static,
    ) -> Self {
        self.others.push((prefix.into(), Arc::new(make)));
        self
    }

    /// Store new snapshots with this added method. The setting can only name a
    /// built-in one.
    pub fn storing_with(mut self, prefix: &str) -> Self {
        self.for_new = Some(prefix.into());
        self
    }

    fn prefixes(&self) -> impl Iterator<Item = &str> {
        let others = self.others.iter().map(|(prefix, _)| prefix.as_str());
        std::iter::once(GIT_REFS).chain(others)
    }

    /// What the ID of a new snapshot begins with.
    pub fn for_new(&self, setting: SnapshotMethodName) -> &str {
        self.for_new.as_deref().unwrap_or(setting.id_prefix())
    }

    /// The names of the methods whose IDs this awman can use.
    pub fn readable(&self) -> Vec<String> {
        self.prefixes().map(name_of).collect()
    }

    /// Refuse an ID of a method that isn't here.
    pub fn check(&self, id: &SnapshotId) -> std::result::Result<(), SnapshotIdError> {
        if self.prefixes().any(|prefix| prefix == id.method()) {
            return Ok(());
        }
        let method = id.method().into();
        Err(SnapshotIdError::UnknownMethod { method })
    }
}

/// A method's name without the version of its IDs.
pub fn name_of(prefix: &str) -> String {
    let name = prefix.rsplit_once('.').map_or(prefix, |(name, _)| name);
    name.into()
}

impl GitEngine {
    /// The snapshots of the repository at `url`, whatever made them.
    pub fn snapshot_store(&self, url: String, transport: HostGitTransport) -> SnapshotStore {
        let git = GitRefs {
            engine: self.clone(),
            url,
            transport,
        };
        let others = self.snapshot_methods.others.iter();
        let others = others.map(|(prefix, make)| (prefix.clone(), make(&git)));
        SnapshotStore {
            others: others.collect(),
            git,
        }
    }
}

/// All methods, for one repository.
#[derive(Clone)]
pub struct SnapshotStore {
    /// It also keeps the refs that note awman's own pushes, because only that
    /// can happen in the same push as the branch.
    pub git: GitRefs,
    others: Vec<(String, Arc<dyn SnapshotMethod>)>,
}

impl SnapshotStore {
    fn all(&self) -> impl Iterator<Item = (&str, &dyn SnapshotMethod)> {
        let git: (&str, &dyn SnapshotMethod) = (GIT_REFS, &self.git);
        let others = self.others.iter();
        std::iter::once(git).chain(others.map(|(prefix, method)| (prefix.as_str(), &**method)))
    }

    fn of(&self, id: &SnapshotId) -> Result<&dyn SnapshotMethod> {
        let mut all = self.all();
        let found = all.find(|(prefix, _)| *prefix == id.method());
        found.map(|(_, method)| method).ok_or_else(|| {
            EngineError::Git(format!("snapshot method '{}' is not here", id.method()))
        })
    }
}

impl SnapshotMethod for SnapshotStore {
    fn store(
        &self,
        source: &RemotePushGit,
        id: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()> {
        self.of(id)?.store(source, id, sink, guard)
    }

    fn is_stored(
        &self,
        id: &SnapshotId,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<bool> {
        self.of(id)?.is_stored(id, sink, guard)
    }

    fn fetch(
        &self,
        id: &SnapshotId,
        target: &RemotePushGit,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<()> {
        self.of(id)?.fetch(id, target, sink, guard)
    }

    fn list(
        &self,
        key: &SnapshotKey,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<Vec<SnapshotId>> {
        let mut ids = Vec::new();
        for (_, method) in self.all() {
            ids.extend(method.list(key, sink, guard)?);
        }
        Ok(ids)
    }

    /// The method of `keep` comes first, because only that one can say that it
    /// isn't stored, and then nothing may go.
    fn remove_older(
        &self,
        key: &SnapshotKey,
        epoch: u64,
        keep: Option<&SnapshotId>,
        going: &mut dyn FnMut(&mut Vec<SnapshotId>) -> Result<()>,
        sink: &mut dyn GitFrontend,
        guard: &TransportGuard,
    ) -> Result<SnapshotRemoval> {
        let mut all: Vec<_> = self.all().collect();
        if let Some(keep) = keep {
            self.of(keep)?;
            all.sort_by_key(|(prefix, _)| *prefix != keep.method());
        }
        let mut done = SnapshotRemoval::default();
        for (_, method) in all {
            let more = method.remove_older(key, epoch, keep, going, sink, guard)?;
            done.removed.extend(more.removed);
            done.failed.extend(more.failed);
        }
        Ok(done)
    }
}
