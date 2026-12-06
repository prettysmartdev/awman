//! `context(project)` and namespaced repository contexts through the
//! production launch policy, overlay engine and change tracker.
use crate::support;
use awman::{
    command::{
        commands::launch_policy::LaunchPolicy, context::change_tracker::ContextChangeTracker,
        error::CommandError,
    },
    data::{
        config::{
            overlays::{ContextOverlaySpec, ContextScope, DirectorySpec, OverlayPermission},
            EnvSnapshot,
        },
        context::{ChangeKind, CommandContextRecord, ContextKey},
        fs::{api_paths::ApiPaths, context_dirs::ContextDirResolver},
        message::{UserMessage, UserMessageSink},
        mount_authority::MountAuthority,
        project::*,
        session::{AgentName, RepoContextBinding, Session, SessionOpenOptions},
        workspace::WorkspaceAccess,
    },
    engine::{
        git::GitEngine,
        overlay::{ContextOverlay, OverlayEngine, OverlayRequest},
    },
};
use awman_test_support::{fixtures::RepoBuilder, TestSandbox};
use std::path::{Path, PathBuf};

#[derive(Default)]
struct Sink(Vec<UserMessage>);
impl UserMessageSink for Sink {
    fn write_message(&mut self, message: UserMessage) {
        self.0.push(message);
    }
    fn replay_queued(&mut self) {}
}

struct Fixture {
    sandbox: TestSandbox,
    env: EnvSnapshot,
}

impl Fixture {
    fn new(id: &'static str) -> Self {
        let sandbox = support::sandbox(id);
        let env = support::env_snapshot(&sandbox);
        Self { sandbox, env }
    }

    /// A repository at `work/<dir>` whose origin is `origin`, when given.
    fn repo(&self, dir: &str, origin: Option<&str>) -> PathBuf {
        let repo = RepoBuilder::at(&self.sandbox, self.sandbox.work().join(dir))
            .file("README.md", dir)
            .init();
        if let Some(origin) = origin {
            repo.git(&["remote", "add", "origin", origin]);
        }
        repo.path().canonicalize().unwrap()
    }

    fn resolver(&self) -> ContextDirResolver {
        ContextDirResolver::from_env(&self.env).unwrap()
    }

    fn open(&self, root: &Path) -> Session {
        Session::open_at_directory_root(
            root.to_path_buf(),
            SessionOpenOptions {
                env: Some(self.env.clone()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn project(&self, name: &str, repos: &[(&str, &Path)]) -> ProjectRecord {
        let bindings: Vec<_> = repos
            .iter()
            .map(|(slug, root)| RepoBinding {
                id: RepoBindingId::new(),
                slug: RepoSlug::parse(slug).unwrap(),
                source: BindingSource::Local {
                    root: root.to_path_buf(),
                },
                mount_scope: BindingMountScope::Directory,
            })
            .collect();
        let store = ProjectStore::from_env(&self.env).unwrap();
        let mut record = store
            .create(NewProject {
                name: ProjectName::parse(name).unwrap(),
                primary_repo_id: bindings[0].id,
                repos: bindings,
                setup_source: SetupSource::PrimaryRepo,
                default_agent: None,
            })
            .unwrap();
        // Approval is command-layer authority and not what these tests cover;
        // the pin below goes through the production `Session::pin_project`.
        record.status = ProjectStatus::Ready;
        record
    }

    /// A session pinned to `record` with binding number `primary` as primary.
    fn pinned(&self, record: &ProjectRecord, primary: usize) -> Session {
        let bindings: Vec<_> = record
            .metadata
            .repos
            .iter()
            .map(|binding| {
                let BindingSource::Local { root } = &binding.source else {
                    panic!("local binding");
                };
                PinnedBinding {
                    id: binding.id,
                    slug: binding.slug.clone(),
                    mount_scope: binding.mount_scope,
                    host_root: root.clone(),
                    authority: MountAuthority::local_invocation(root),
                    is_git: true,
                }
            })
            .collect();
        let primary = bindings[primary].clone();
        let pin = ProjectPin {
            project_id: record.metadata.id,
            name: record.metadata.name.clone(),
            dir_name: record.dir_name.clone(),
            config_revision: record.revision.clone(),
            metadata_digest: record.metadata.digest(),
            setup_source: SetupSource::PrimaryRepo,
            setup_root: SetupRoot::Repo {
                root: primary.host_root.clone(),
            },
            bindings,
            primary: primary.id,
            subdir: None,
        };
        let mut session = self.open(&primary.host_root);
        session.set_project_membership(pin.membership()).unwrap();
        session.pin_project(pin, record).unwrap();
        session
    }
}

fn spec(scope: ContextScope, permission: OverlayPermission) -> ContextOverlaySpec {
    ContextOverlaySpec {
        key: None,
        scope,
        permission,
    }
}
fn rw(scope: ContextScope) -> ContextOverlaySpec {
    spec(scope, OverlayPermission::ReadWrite)
}
fn agent() -> AgentName {
    AgentName::new("claude").unwrap()
}

fn resolve(
    policy: LaunchPolicy<'_>,
    specs: &[ContextOverlaySpec],
) -> Result<(Vec<ContextOverlay>, Option<String>), CommandError> {
    policy.resolve_context_overlays(specs, &agent(), None, None, &mut Sink::default())
}

/// A normal named-project launch.
fn launch(
    session: &Session,
    git: &GitEngine,
    specs: &[ContextOverlaySpec],
) -> (Vec<ContextOverlay>, String) {
    let (overlays, prompt) = resolve(
        LaunchPolicy::for_session(session)
            .with_git(git)
            .with_workspace_access(WorkspaceAccess::ReadWrite),
        specs,
    )
    .unwrap();
    (overlays, prompt.unwrap_or_default())
}

fn host<'o>(overlays: &'o [ContextOverlay], guest: &str) -> &'o Path {
    &overlays
        .iter()
        .find(|o| o.container_path == Path::new(guest))
        .unwrap_or_else(|| panic!("no mount at {guest}: {overlays:?}"))
        .host_path
}

fn guests(overlays: &[ContextOverlay]) -> Vec<&str> {
    overlays
        .iter()
        .map(|o| o.container_path.to_str().unwrap())
        .collect()
}

#[test]
fn default_and_unpinned_sessions_are_refused_before_anything_is_created() {
    let f = Fixture::new(
        "command::project::context::default_and_unpinned_sessions_are_refused_before_anything_is_created",
    );
    let root = f.repo("api", None);
    let mut session = f.open(&root);
    for permission in [OverlayPermission::ReadOnly, OverlayPermission::ReadWrite] {
        let specs = [
            rw(ContextScope::Global),
            rw(ContextScope::Repo),
            spec(ContextScope::Project, permission),
        ];
        for policy in [
            LaunchPolicy::for_session(&session),
            LaunchPolicy::for_session(&session).with_workspace_access(WorkspaceAccess::ReadWrite),
        ] {
            assert!(matches!(
                policy.require_context_scopes(&specs),
                Err(CommandError::ProjectContextScope)
            ));
            let error = resolve(policy, &specs).unwrap_err();
            assert_eq!(error.code(), "project_context_scope");
            assert!(error.to_string().contains("context(project)"), "{error}");
        }
    }
    assert!(
        !f.resolver().awman_home().join("context").exists(),
        "no scope, including a repo or global alias, was prepared"
    );
    // Default keeps its single repository mount and writable permission, even
    // in a read-only launch.
    let (overlays, prompt) = resolve(
        LaunchPolicy::for_session(&session).with_workspace_access(WorkspaceAccess::ReadOnly),
        &[rw(ContextScope::Repo)],
    )
    .unwrap();
    assert_eq!(guests(&overlays), ["/awman/context/repo"]);
    assert_eq!(overlays[0].permission, OverlayPermission::ReadWrite);
    assert!(!prompt.unwrap().contains("/awman/context/project"));

    // A named session without a pinned invocation resolves neither scope.
    let record = f.project("Payments", &[("api", &root)]);
    session
        .set_project_membership(ProjectMembership {
            project_id: record.metadata.id,
            primary: record.metadata.primary_repo_id,
            subdir: None,
        })
        .unwrap();
    for scope in [ContextScope::Project, ContextScope::Repo] {
        let error = resolve(
            LaunchPolicy::for_session(&session).with_workspace_access(WorkspaceAccess::ReadWrite),
            &[rw(scope)],
        )
        .unwrap_err();
        assert_eq!(error.code(), "project_plan_missing");
    }
    assert!(!f.resolver().project_dir(record.metadata.id).exists());
    f.sandbox.finish();
}

#[test]
fn named_contexts_are_ordered_namespaced_and_clamped_by_the_declared_access() {
    let f = Fixture::new(
        "command::project::context::named_contexts_are_ordered_namespaced_and_clamped_by_the_declared_access",
    );
    let api = f.repo("api", Some("https://github.com/acme/api.git"));
    let web = f.repo("web", Some("https://github.com/acme/web.git"));
    let record = f.project("Payments", &[("api", &api), ("web", &web)]);
    let session = f.pinned(&record, 0);
    let git = GitEngine::with_env(f.env.clone());
    let resolver = f.resolver();

    // Worst-case source order, with a duplicate that must not win.
    let specs = [
        rw(ContextScope::Workflow),
        rw(ContextScope::Repo),
        spec(ContextScope::Project, OverlayPermission::ReadOnly),
        rw(ContextScope::Global),
        rw(ContextScope::Project),
    ];
    let error = resolve(LaunchPolicy::for_session(&session).with_git(&git), &specs).unwrap_err();
    assert_eq!(
        error.code(),
        "project_plan_missing",
        "an undeclared access never mounts project knowledge"
    );

    let (overlays, prompt) = launch(&session, &git, &specs);
    assert_eq!(
        guests(&overlays),
        [
            "/awman/context/global",
            "/awman/context/project",
            "/awman/context/repo",
            "/awman/context/repos/web",
            "/awman/context/workflow",
        ]
    );
    assert_eq!(
        host(&overlays, "/awman/context/project"),
        resolver.project_dir(record.metadata.id)
    );
    assert_eq!(
        host(&overlays, "/awman/context/repo"),
        resolver.repo_dir(Some("https://github.com/acme/api.git"), &api)
    );
    assert_eq!(
        host(&overlays, "/awman/context/repos/web"),
        resolver.repo_dir(Some("https://github.com/acme/web.git"), &web)
    );
    assert_eq!(overlays[1].permission, OverlayPermission::ReadOnly);
    assert!(overlays
        .iter()
        .enumerate()
        .all(|(i, o)| i == 1 || o.permission == OverlayPermission::ReadWrite));
    let positions: Vec<_> = [
        "## Global Developer Context",
        "## Project Context",
        "## Repository-Specific Context",
        "\"web\" → \"/awman/context/repos/web\" (rw)",
        "## Workflow Context",
    ]
    .iter()
    .map(|marker| prompt.find(marker).unwrap_or_else(|| panic!("{marker}")))
    .collect();
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{prompt}");
    assert!(prompt.contains("/awman/context/project (read-only)"));
    assert!(
        !prompt.contains(f.sandbox.root().to_str().unwrap()),
        "no host path reaches the prompt"
    );

    let (clamped, prompt) = resolve(
        LaunchPolicy::for_session(&session)
            .with_git(&git)
            .with_workspace_access(WorkspaceAccess::ReadOnly),
        &[
            rw(ContextScope::Global),
            rw(ContextScope::Project),
            rw(ContextScope::Repo),
            rw(ContextScope::Workflow),
        ],
    )
    .unwrap();
    for overlay in &clamped {
        let expected = match overlay.scope {
            ContextScope::Project | ContextScope::Repo => OverlayPermission::ReadOnly,
            _ => OverlayPermission::ReadWrite,
        };
        assert_eq!(overlay.permission, expected, "{overlay:?}");
    }
    let prompt = prompt.unwrap();
    assert!(prompt.contains("/awman/context/project (read-only)"));
    assert!(prompt.contains("/awman/context/repos/web\" (ro)"));

    // Project context is optional and independent of repository context.
    let (only, prompt) = launch(&session, &git, &[rw(ContextScope::Project)]);
    assert_eq!(guests(&only), ["/awman/context/project"]);
    assert!(!prompt.contains("/awman/context/repo"));
    let (none, _) = launch(&session, &git, &[rw(ContextScope::Global)]);
    assert_eq!(guests(&none), ["/awman/context/global"]);
    f.sandbox.finish();
}

#[test]
fn project_knowledge_follows_the_project_and_repo_knowledge_follows_the_repo() {
    let f = Fixture::new(
        "command::project::context::project_knowledge_follows_the_project_and_repo_knowledge_follows_the_repo",
    );
    let shared = f.repo("shared", Some("https://github.com/acme/shared.git"));
    let web = f.repo("web", Some("https://github.com/acme/web.git"));
    let other = f.repo("other", Some("https://github.com/acme/other.git"));
    let first = f.project("Payments", &[("shared", &shared), ("web", &web)]);
    let second = f.project("Search", &[("shared", &shared), ("other", &other)]);
    let git = GitEngine::with_env(f.env.clone());
    let specs = [rw(ContextScope::Project), rw(ContextScope::Repo)];

    let session = f.pinned(&first, 0);
    let (a, _) = launch(&session, &git, &specs);
    std::fs::write(
        host(&a, "/awman/context/project").join("note.md"),
        "payments",
    )
    .unwrap();
    let (b, _) = launch(&f.pinned(&second, 0), &git, &specs);
    assert_eq!(
        host(&a, "/awman/context/repo"),
        host(&b, "/awman/context/repo")
    );
    assert_ne!(
        host(&a, "/awman/context/project"),
        host(&b, "/awman/context/project")
    );
    assert!(!host(&b, "/awman/context/project").join("note.md").exists());
    assert!(b.iter().all(|o| !o.container_path.ends_with("repos/web")));

    // Changing the primary and renaming keep the project store.
    let mut renamed = first.clone();
    renamed.metadata.name = ProjectName::parse("Billing").unwrap();
    renamed.settings.project = Some(renamed.metadata.clone());
    let (c, _) = launch(&f.pinned(&renamed, 1), &git, &specs);
    assert_eq!(
        host(&c, "/awman/context/project"),
        host(&a, "/awman/context/project")
    );
    assert_eq!(
        host(&c, "/awman/context/repo"),
        host(&a, "/awman/context/repos/web")
    );
    assert_eq!(
        host(&c, "/awman/context/repos/shared"),
        host(&a, "/awman/context/repo")
    );

    // A run checkout and a restarted session resolve the same stores.
    let checkout = f.sandbox.work().join("run-checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let worktree =
        Session::open_worktree_for(checkout.clone(), checkout.clone(), &session).unwrap();
    for session in [worktree, f.pinned(&first, 0)] {
        let (again, _) = launch(&session, &git, &specs);
        assert_eq!(
            again.iter().map(|o| &o.host_path).collect::<Vec<_>>(),
            a.iter().map(|o| &o.host_path).collect::<Vec<_>>()
        );
    }
    assert_eq!(
        std::fs::read_to_string(host(&a, "/awman/context/project").join("note.md")).unwrap(),
        "payments"
    );
    f.sandbox.finish();
}

#[test]
fn session_keys_name_only_the_primary_and_frozen_identities_survive_origin_changes() {
    let f = Fixture::new(
        "command::project::context::session_keys_name_only_the_primary_and_frozen_identities_survive_origin_changes",
    );
    let api = f.repo("api", Some("https://github.com/acme/api.git"));
    let web = f.repo("web", Some("https://github.com/acme/web.git"));
    let record = f.project("Payments", &[("api", &api), ("web", &web)]);
    let mut session = f.pinned(&record, 0);
    let git = GitEngine::with_env(f.env.clone());
    let resolver = f.resolver();
    let specs = [rw(ContextScope::Repo)];

    let admitted = LaunchPolicy::for_session(&session)
        .with_git(&git)
        .resolve_context_identities()
        .unwrap();
    assert!(
        !resolver.awman_home().join("context").exists(),
        "admission creates nothing"
    );
    let (before, _) = launch(&session, &git, &specs);
    for (root, name) in [(&api, "api"), (&web, "web")] {
        let moved = format!("https://github.com/elsewhere/{name}.git");
        f.sandbox
            .command("git")
            .args(["remote", "set-url", "origin", &moved])
            .current_dir(root)
            .label("git remote")
            .run()
            .assert_success();
    }
    let (inferred, _) = launch(&session, &git, &specs);
    assert_ne!(inferred[0].host_path, before[0].host_path);
    assert_ne!(inferred[1].host_path, before[1].host_path);
    let stored = admitted.to_map();
    let restored = awman::data::context::RepoContextIdentities::from_map(&stored).unwrap();
    let (retried, _) = resolve(
        LaunchPolicy::for_session(&session)
            .with_git(&git)
            .with_workspace_access(WorkspaceAccess::ReadWrite)
            .with_context_identities(restored),
        &specs,
    )
    .unwrap();
    assert_eq!(retried, before);
    let error = resolve(
        LaunchPolicy::for_session(&session)
            .with_git(&git)
            .with_workspace_access(WorkspaceAccess::ReadWrite)
            .with_context_identities(Default::default()),
        &specs,
    )
    .unwrap_err();
    assert!(error.to_string().contains("identity"), "{error}");

    let key = ContextKey::parse("team-key").unwrap();
    let mut keyed = rw(ContextScope::Repo);
    keyed.key = Some(key.clone());
    let (overlays, _) = launch(&session, &git, &[keyed]);
    assert_eq!(
        host(&overlays, "/awman/context/repo"),
        resolver.keyed_repo_dir(&key)
    );
    assert_eq!(
        host(&overlays, "/awman/context/repos/web"),
        inferred[1].host_path
    );
    session.set_repo_context(RepoContextBinding::Keyed(key.clone()));
    let (overlays, _) = launch(&session, &git, &specs);
    assert_eq!(
        host(&overlays, "/awman/context/repo"),
        resolver.keyed_repo_dir(&key)
    );
    assert_eq!(
        host(&overlays, "/awman/context/repos/web"),
        inferred[1].host_path
    );
    f.sandbox.finish();
}

fn mounts(
    session: &Session,
    contexts: Vec<ContextOverlay>,
    directories: Vec<DirectorySpec>,
) -> Result<Vec<(PathBuf, PathBuf, OverlayPermission)>, String> {
    OverlayEngine::new(session)
        .unwrap()
        .build_scoped_profile_overlays(
            session,
            &OverlayRequest {
                context_overlays: contexts,
                directories,
                ..Default::default()
            },
            None,
            &[],
            None,
        )
        .map(|overlays| {
            overlays
                .overlays
                .into_iter()
                .map(|o| (o.host_path, o.container_path, o.permission))
                .collect()
        })
        .map_err(|e| e.to_string())
}

fn dir(host: &Path, container: &str, permission: OverlayPermission) -> DirectorySpec {
    DirectorySpec {
        host: host.to_string_lossy().into_owned(),
        container: container.into(),
        permission,
    }
}

#[test]
fn project_mounts_cannot_be_dropped_hidden_aliased_or_reached_through_dir_overlays() {
    let f = Fixture::new(
        "command::project::context::project_mounts_cannot_be_dropped_hidden_aliased_or_reached_through_dir_overlays",
    );
    // Same directory names without remotes share one inferred repo store.
    let api = f.repo("one/service", None);
    let twin = f.repo("two/service", None);
    let record = f.project("Payments", &[("api", &api), ("twin", &twin)]);
    let other = f.project("Search", &[("api", &api)]);
    let session = f.pinned(&record, 0);
    let git = GitEngine::with_env(f.env.clone());
    let specs = [rw(ContextScope::Project), rw(ContextScope::Repo)];
    let (contexts, _) = launch(&session, &git, &specs);
    let repo_store = host(&contexts, "/awman/context/repo").to_path_buf();
    let project_store = host(&contexts, "/awman/context/project").to_path_buf();
    assert_eq!(host(&contexts, "/awman/context/repos/twin"), repo_store);

    let built = mounts(&session, contexts.clone(), vec![]).unwrap();
    let mut destinations: Vec<_> = built.iter().map(|m| m.1.to_str().unwrap()).collect();
    destinations.sort_unstable();
    assert_eq!(
        destinations,
        [
            "/awman/context/project",
            "/awman/context/repo",
            "/awman/context/repos/twin",
        ]
    );

    // A same-permission alias elsewhere is added without displacing a context.
    let alias = dir(&repo_store, "/data/notes", OverlayPermission::ReadWrite);
    assert_eq!(
        mounts(&session, contexts.clone(), vec![alias])
            .unwrap()
            .len(),
        4
    );
    let elsewhere = f.sandbox.work().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    for destination in [
        "/awman",
        "/awman/context",
        "/awman/context/project",
        "/awman/context/project/sub",
        "/awman/context/repos",
        "/awman/context/repos/twin",
        "/awman/context/x/../project",
        "/awman/context/repo",
    ] {
        let overlay = dir(&elsewhere, destination, OverlayPermission::ReadOnly);
        assert!(
            mounts(&session, contexts.clone(), vec![overlay]).is_err(),
            "{destination}"
        );
    }

    // A read-only run cannot write through another overlay, at either depth.
    let (read_only, _) = resolve(
        LaunchPolicy::for_session(&session)
            .with_git(&git)
            .with_workspace_access(WorkspaceAccess::ReadOnly),
        &specs,
    )
    .unwrap();
    std::fs::create_dir_all(repo_store.join("nested")).unwrap();
    let home = f.resolver().awman_home().to_path_buf();
    for source in [
        repo_store.clone(),
        repo_store.join("nested"),
        home.join("context/repo"),
    ] {
        let writable = dir(&source, "/data/alias", OverlayPermission::ReadWrite);
        let error = mounts(&session, read_only.clone(), vec![writable]).unwrap_err();
        assert!(error.contains("different permissions"), "{error}");
    }

    // No session, named or Default, reaches a project store through dir().
    let other_store = f.resolver().project_dir(other.metadata.id);
    std::fs::create_dir_all(&other_store).unwrap();
    let plain = f.open(&api);
    for session in [&session, &plain] {
        for source in [
            other_store.clone(),
            project_store.clone(),
            home.join("context/project"),
            home.join("context"),
        ] {
            let overlay = dir(&source, "/data/projects", OverlayPermission::ReadOnly);
            let error = mounts(session, vec![], vec![overlay]).unwrap_err();
            assert!(error.contains("context(project)"), "{error}");
        }
    }

    // Default keeps merging a directory overlay with a same-source context.
    let (default_contexts, _) = resolve(
        LaunchPolicy::for_session(&plain).with_git(&git),
        &[rw(ContextScope::Repo)],
    )
    .unwrap();
    let alias = dir(&repo_store, "/data/notes", OverlayPermission::ReadOnly);
    assert_eq!(
        mounts(&plain, default_contexts, vec![alias]).unwrap(),
        vec![(
            repo_store,
            PathBuf::from("/data/notes"),
            OverlayPermission::ReadOnly
        )]
    );
    f.sandbox.finish();
}

#[test]
fn command_change_tracking_keeps_project_and_repo_listings_apart() {
    let f = Fixture::new(
        "command::project::context::command_change_tracking_keeps_project_and_repo_listings_apart",
    );
    let api = f.repo("api", Some("https://github.com/acme/api.git"));
    let record = f.project("Payments", &[("api", &api)]);
    let git = GitEngine::with_env(f.env.clone());
    let paths = ApiPaths::at_root(f.sandbox.work().join("api-state"));
    let session = f.pinned(&record, 0);
    let (overlays, _) = launch(
        &session,
        &git,
        &[rw(ContextScope::Project), rw(ContextScope::Repo)],
    );

    let tracker = ContextChangeTracker::begin(&paths, &session, &git, "session", "command", 1);
    std::fs::write(host(&overlays, "/awman/context/project").join("p.md"), "p").unwrap();
    std::fs::write(host(&overlays, "/awman/context/repo").join("r.md"), "r").unwrap();
    tracker.finish();
    let changed = |record: Option<CommandContextRecord>| match record {
        Some(CommandContextRecord::Final { changes, .. }) => changes
            .into_iter()
            .map(|c| (c.path, c.change))
            .collect::<Vec<_>>(),
        other => panic!("expected a final record, got {other:?}"),
    };
    assert_eq!(
        changed(CommandContextRecord::read_project_final(&paths, "session", "command").unwrap()),
        [("p.md".to_string(), ChangeKind::Added)]
    );
    assert_eq!(
        changed(CommandContextRecord::read_final(&paths, "session", "command").unwrap()),
        [("r.md".to_string(), ChangeKind::Added)]
    );

    // A Default session records no project listing.
    ContextChangeTracker::begin(&paths, &f.open(&api), &git, "session", "default", 1).finish();
    assert!(
        CommandContextRecord::read_project_start(&paths, "session", "default")
            .unwrap()
            .is_none()
    );
    f.sandbox.finish();
}

/// Security review H2/M1/L4: a general `dir()` overlay, built through the
/// same overlay engine that agent launches and setup/teardown phase
/// containers use, never mounts awman's own state (the projects directory,
/// the approval and trust stores, global configuration) in any session, and
/// never a credential store in a named project.
#[test]
fn dir_overlays_never_mount_awman_state_or_credential_stores() {
    let f = Fixture::new(
        "command::project::context::dir_overlays_never_mount_awman_state_or_credential_stores",
    );
    let api = f.repo("api", None);
    let record = f.project("Payments", &[("api", &api)]);
    let named = f.pinned(&record, 0);
    let plain = f.open(&api);
    let config = awman::data::fs::data_paths::config_home(&f.env).unwrap();
    let data = awman::data::fs::data_paths::data_home(&f.env).unwrap();
    let approvals = data.join("project-approvals.json");
    if !approvals.exists() {
        std::fs::write(&approvals, "{}").unwrap();
    }
    let projects = config.join("projects");
    let protected = [
        projects.clone(),
        projects.join(record.dir_name.as_str()),
        approvals,
        config.clone(),
        data.clone().into(),
        // A directory that contains the awman home.
        config.parent().unwrap().to_path_buf(),
    ];
    for session in [&named, &plain] {
        for source in &protected {
            let overlay = dir(source, "/data/state", OverlayPermission::ReadWrite);
            let error = mounts(session, vec![], vec![overlay]).unwrap_err();
            assert!(
                error.contains("protected host state") || error.contains("daemon control"),
                "{}: {error}",
                source.display()
            );
        }
    }
    // Credential stores the earlier list missed are refused in a project.
    let home = f.env.home_dir().unwrap();
    for entry in [".gnupg", ".password-store", ".ssh"] {
        let source = home.join(entry);
        std::fs::create_dir_all(&source).unwrap();
        let overlay = dir(&source, "/data/keys", OverlayPermission::ReadOnly);
        let error = mounts(&named, vec![], vec![overlay]).unwrap_err();
        assert!(error.contains("protected host state"), "{entry}: {error}");
    }
    let ssh = awman::data::config::overlays::parse_overlay_list_with_env("ssh()", &f.env).unwrap();
    let collected = named
        .effective_config()
        .collected_overlays(ssh, None, None)
        .unwrap();
    assert_eq!(collected.ssh_directories.len(), 1);
    let ssh_mounts = OverlayEngine::new(&named)
        .unwrap()
        .build_scoped_profile_overlays(
            &named,
            &OverlayRequest {
                ssh_directories: collected.ssh_directories,
                ..Default::default()
            },
            None,
            &[],
            None,
        )
        .unwrap();
    assert_eq!(ssh_mounts.overlays.len(), 1);
    assert_eq!(
        ssh_mounts.overlays[0].host_path,
        home.join(".ssh").canonicalize().unwrap()
    );
    assert_eq!(
        ssh_mounts.overlays[0].permission,
        OverlayPermission::ReadOnly
    );
    let forged = OverlayEngine::new(&named)
        .unwrap()
        .build_scoped_profile_overlays(
            &named,
            &OverlayRequest {
                ssh_directories: vec![dir(
                    &home.join(".ssh"),
                    "/data/keys",
                    OverlayPermission::ReadWrite,
                )],
                ..Default::default()
            },
            None,
            &[],
            None,
        )
        .unwrap_err();
    assert!(forged.to_string().contains("invalid ssh() mount grant"));
    #[cfg(unix)]
    {
        std::fs::remove_dir(home.join(".ssh")).unwrap();
        std::os::unix::fs::symlink(home.join(".gnupg"), home.join(".ssh")).unwrap();
        let alias = OverlayEngine::new(&named)
            .unwrap()
            .build_scoped_profile_overlays(
                &named,
                &OverlayRequest {
                    ssh_directories: vec![dir(
                        &home.join(".ssh"),
                        "~/.ssh",
                        OverlayPermission::ReadOnly,
                    )],
                    ..Default::default()
                },
                None,
                &[],
                None,
            )
            .unwrap_err();
        assert!(alias.to_string().contains("must be a real directory"));
    }
    // An ordinary directory is still mounted.
    let ordinary = f.sandbox.work().join("ordinary");
    std::fs::create_dir_all(&ordinary).unwrap();
    for session in [&named, &plain] {
        let overlay = dir(&ordinary, "/data/ordinary", OverlayPermission::ReadOnly);
        assert_eq!(mounts(session, vec![], vec![overlay]).unwrap().len(), 1);
    }
    f.sandbox.finish();
}
