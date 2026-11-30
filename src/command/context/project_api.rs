//! Project context: typed list/get/put/delete over one project's
//! `context(project)` directory.
//!
//! Every operation takes the Layer 2 authorization proof for its own action; a
//! project UUID alone grants nothing, and the proof is the only source of the
//! directory. Construct the proof per request. Concurrency, `If-Match` and
//! error rules are those of the keyed repo context (`repo_api`): API writes to
//! one project are serialized in-process, while an agent writing the mounted
//! directory is outside that lock and the last writer wins.
use super::{
    repo_api::{parse_if_match, parse_path, resolve_condition, store_error, KeyLocks},
    ContextApiError,
};
use crate::data::{
    context::{ContextFileMeta, ProjectContextStore, RepoContextStore, WriteOutcome},
    fs::context_dirs::ContextDirResolver,
    project::{AuthorizedProjectAccess, ProjectAction},
};
use std::sync::atomic::AtomicBool;

pub struct ProjectContextService {
    resolver: ContextDirResolver,
    locks: KeyLocks,
}

impl ProjectContextService {
    pub fn new(resolver: ContextDirResolver) -> Self {
        Self {
            resolver,
            locks: KeyLocks::shared(),
        }
    }

    /// Every regular file of the project's context, sorted by path. Requires
    /// `ContextRead`. A project with no directory yet has an empty list.
    pub fn list(
        &self,
        access: &AuthorizedProjectAccess,
        cancelled: &AtomicBool,
    ) -> Result<Vec<ContextFileMeta>, ContextApiError> {
        self.store(access, ProjectAction::ContextRead)?
            .list(cancelled)
            .map_err(store_error)
    }

    /// One file. Requires `ContextRead`.
    pub fn get(
        &self,
        access: &AuthorizedProjectAccess,
        path: &str,
    ) -> Result<(Vec<u8>, ContextFileMeta), ContextApiError> {
        let store = self.store(access, ProjectAction::ContextRead)?;
        let path = parse_path(path)?;
        store.read(&path).map_err(store_error)
    }

    /// Create or replace one file. Requires `ContextWrite`. `if_match` is the
    /// raw `If-Match` header: the file's sha256, or `*` (the file must exist).
    pub fn put(
        &self,
        access: &AuthorizedProjectAccess,
        path: &str,
        bytes: &[u8],
        if_match: Option<&str>,
    ) -> Result<(ContextFileMeta, WriteOutcome), ContextApiError> {
        let store = self.store(access, ProjectAction::ContextWrite)?;
        let path = parse_path(path)?;
        let condition = parse_if_match(if_match)?;
        let lock = self.locks.for_dir(store.dir());
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let precondition = resolve_condition(&store, &path, condition)?;
        store
            .write(&path, bytes, &precondition)
            .map_err(store_error)
    }

    /// Delete one file. Requires `ContextWrite`. A missing file is `NotFound`.
    pub fn delete(
        &self,
        access: &AuthorizedProjectAccess,
        path: &str,
        if_match: Option<&str>,
    ) -> Result<(), ContextApiError> {
        let store = self.store(access, ProjectAction::ContextWrite)?;
        let path = parse_path(path)?;
        let condition = parse_if_match(if_match)?;
        let lock = self.locks.for_dir(store.dir());
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let precondition = resolve_condition(&store, &path, condition)?;
        store.delete(&path, &precondition).map_err(store_error)
    }

    fn store(
        &self,
        access: &AuthorizedProjectAccess,
        action: ProjectAction,
    ) -> Result<RepoContextStore, ContextApiError> {
        access.require(access.project_id(), action).map_err(|_| {
            ContextApiError::Forbidden("project context access is not authorized".into())
        })?;
        ProjectContextStore::open(&self.resolver, access.project_id()).map_err(|error| {
            tracing::warn!(%error, "Project context directory refused");
            ContextApiError::Data(error)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{config::EnvSnapshot, project::*};
    use awman_test_support::{TestCase, TestSandbox};

    fn record(store: &ProjectStore, s: &TestSandbox, name: &str) -> ProjectRecord {
        let root = s.work().join(name);
        std::fs::create_dir_all(&root).unwrap();
        let binding = RepoBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(name).unwrap(),
            source: BindingSource::Local {
                root: root.canonicalize().unwrap(),
            },
            mount_scope: BindingMountScope::Directory,
        };
        store
            .create(NewProject {
                name: ProjectName::parse(name).unwrap(),
                primary_repo_id: binding.id,
                repos: vec![binding],
                setup_source: SetupSource::PrimaryRepo,
                default_agent: None,
            })
            .unwrap()
    }

    fn proof(record: &ProjectRecord, action: ProjectAction) -> AuthorizedProjectAccess {
        AuthorizedProjectAccess::checked(record, "local-owner".into(), action).unwrap()
    }

    #[test]
    fn editing_requires_the_matching_action_and_stays_inside_one_project() {
        let s = TestSandbox::for_test(TestCase::component(
            "command::context::project_api::tests::editing_requires_the_matching_action_and_stays_inside_one_project",
        ));
        let env = EnvSnapshot::with_overrides([(
            "AWMAN_HOME",
            s.awman_home().to_string_lossy().into_owned(),
        )]);
        let store = ProjectStore::from_env(&env).unwrap();
        let first = record(&store, &s, "first");
        let second = record(&store, &s, "second");
        let resolver = ContextDirResolver::from_env(&env).unwrap();
        let service = ProjectContextService::new(resolver.clone());
        let read = proof(&first, ProjectAction::ContextRead);
        let write = proof(&first, ProjectAction::ContextWrite);
        let cancelled = AtomicBool::new(false);

        assert!(service.list(&read, &cancelled).unwrap().is_empty());
        let dir = resolver.project_dir(first.metadata.id);
        assert!(!dir.exists(), "inspection creates nothing");

        for action in [
            ProjectAction::Inspect,
            ProjectAction::Launch,
            ProjectAction::Edit,
            ProjectAction::ContextRead,
        ] {
            let access = proof(&first, action);
            assert_eq!(
                service
                    .put(&access, "notes.md", b"x", None)
                    .unwrap_err()
                    .code(),
                "forbidden",
                "{action:?}"
            );
            assert_eq!(
                service
                    .delete(&access, "notes.md", None)
                    .unwrap_err()
                    .code(),
                "forbidden",
                "{action:?}"
            );
        }
        assert_eq!(
            service.list(&write, &cancelled).unwrap_err().code(),
            "forbidden"
        );
        assert_eq!(
            service.get(&write, "notes.md").unwrap_err().code(),
            "forbidden"
        );
        assert!(!dir.exists());

        #[cfg(unix)]
        {
            let (meta, outcome) = service.put(&write, "notes.md", b"shared", None).unwrap();
            assert_eq!(outcome, WriteOutcome::Created);
            assert_eq!(std::fs::read(dir.join("notes.md")).unwrap(), b"shared");
            assert_eq!(service.get(&read, "notes.md").unwrap().0, b"shared");
            assert_eq!(service.list(&read, &cancelled).unwrap(), vec![meta.clone()]);
            let other = proof(&second, ProjectAction::ContextRead);
            assert!(service.list(&other, &cancelled).unwrap().is_empty());
            assert_eq!(
                service.get(&other, "notes.md").unwrap_err().code(),
                "not_found"
            );
            assert_eq!(
                service
                    .put(&write, "notes.md", b"stale", Some("0000"))
                    .unwrap_err()
                    .code(),
                "precondition_failed"
            );
            assert_eq!(
                service
                    .put(&write, "../escape", b"x", None)
                    .unwrap_err()
                    .code(),
                "invalid_request"
            );
            service
                .delete(&write, "notes.md", Some(&meta.sha256))
                .unwrap();
            assert!(service.list(&read, &cancelled).unwrap().is_empty());

            // A project context replaced by a link into another one is refused.
            std::fs::remove_dir_all(&dir).unwrap();
            let target = resolver.project_dir(second.metadata.id);
            std::fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, &dir).unwrap();
            let refused = service.put(&write, "notes.md", b"x", None).unwrap_err();
            assert_eq!(refused.code(), "internal");
            assert!(!target.join("notes.md").exists());
        }
        s.finish();
    }
}
