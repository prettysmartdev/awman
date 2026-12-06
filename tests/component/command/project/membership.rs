//! Session membership, per-invocation pinning and the instance grouping
//! projection (WI 0045 §6.2–6.3), over private repos/homes.
use crate::support;
use awman::command::instance::projects::{abbreviations, InstanceProjects};
use awman::command::project::ops::*;
use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
use awman::data::ids::TabId;
use awman::data::instance_snapshot::ProjectEntryStatus;
use awman::data::project::ProjectErrorCode;
use awman::data::project::*;
use awman::data::session::{Session, SessionId, SessionOpenOptions, StaticGitRootResolver};
use awman::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;
use std::path::Path;

fn local(path: &Path) -> RepoDraft {
    RepoDraft {
        slug: None,
        source: RepoDraftSource::Local {
            path: path.to_path_buf(),
        },
        mount_scope: None,
    }
}
fn create(
    store: &ProjectStore,
    git: &GitEngine,
    env: &awman::data::config::EnvSnapshot,
    name: &str,
    repos: &[&Path],
) -> ProjectRecord {
    ProjectOperations::new(store, git, env, BindingAuthorizer::LocalOwner)
        .create(&ProjectDraft {
            name: name.into(),
            repos: repos.iter().map(|p| local(p)).collect(),
            primary: 0,
            setup_source: SetupSource::PrimaryRepo,
            default_agent: None,
        })
        .unwrap()
        .record
}

#[test]
fn new_tabs_inherit_bindings_and_each_invocation_pins_the_current_record() {
    let s = support::sandbox(
        "command::project::membership::new_tabs_inherit_bindings_and_each_invocation_pins_the_current_record",
    );
    let api = RepoBuilder::new(&s, "api").file("src/main.rs", "").init();
    let web = RepoBuilder::new(&s, "web").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let record = create(&store, &git, &env, "Payments", &[api.path(), web.path()]);
    let web_id = record.metadata.binding_by_slug("web").unwrap().id;
    let binder = ProjectSessionBinder::new(&store, &git).with_env(&env);
    let owner = BindingAuthorizer::LocalOwner;

    // Default primary, then an explicit primary with a validated subdir.
    let (membership, pin) = binder
        .membership_for_tab(record.metadata.id, None, None, &owner)
        .unwrap();
    assert_eq!(membership.primary, record.metadata.primary_repo_id);
    assert_eq!(pin.bindings.len(), 2, "a tab inherits every binding");
    let (sub, _) = binder
        .membership_for_tab(record.metadata.id, None, Some("src".into()), &owner)
        .unwrap();
    assert_eq!(sub.subdir.as_deref(), Some("src"));
    for escape in ["../web", "/etc", "missing"] {
        assert!(
            binder
                .membership_for_tab(record.metadata.id, None, Some(escape.into()), &owner)
                .is_err(),
            "{escape} must not leave the binding"
        );
    }
    // A browser may open only tabs whose every binding is in its contexts.
    let roots = [api.path().to_path_buf()];
    let refused = binder
        .membership_for_tab(
            record.metadata.id,
            Some(web_id),
            None,
            &BindingAuthorizer::LaunchContext { roots: &roots },
        )
        .unwrap_err();
    assert_eq!(
        refused.project_code(),
        Some(ProjectErrorCode::ProjectBindingUnauthorized)
    );

    // Pin onto a real session: config revision, bindings, setup source and
    // the primary's directory are fixed for the invocation.
    let primary_root = pin.primary_binding().host_root.clone();
    let mut session = Session::open_or_workdir_fallback(
        primary_root.clone(),
        &StaticGitRootResolver::new(&primary_root),
        SessionOpenOptions {
            env: Some(env.clone()),
            project: Some(membership.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(session.project_key(), ProjectKey::Named(record.metadata.id));
    binder.pin_for_invocation(&mut session, &owner).unwrap();
    let pinned = session.project().unwrap().clone();
    assert_eq!(pinned.config_revision, record.revision);
    assert_eq!(pinned.setup_source, SetupSource::PrimaryRepo);
    assert_eq!(session.git_root(), primary_root.as_path());
    assert_eq!(
        pinned
            .bindings
            .iter()
            .map(|b| b.slug.as_str())
            .collect::<Vec<_>>(),
        ["api", "web"]
    );

    // An edit made elsewhere changes the next invocation's pin; a removed
    // primary makes the tab unavailable rather than Default.
    let ops = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner);
    let edited = ops
        .edit(
            record.metadata.id,
            &record.revision,
            ProjectEdit::SetPrimary { repo: web_id },
        )
        .unwrap()
        .record;
    binder.pin_for_invocation(&mut session, &owner).unwrap();
    assert_eq!(session.project().unwrap().config_revision, edited.revision);
    assert_eq!(
        pinned.config_revision, record.revision,
        "the earlier pin is unchanged"
    );
    ops.edit(
        record.metadata.id,
        &edited.revision,
        ProjectEdit::RemoveRepo {
            repo: membership.primary,
        },
    )
    .unwrap();
    let gone = binder.pin_for_invocation(&mut session, &owner).unwrap_err();
    assert_eq!(
        gone.project_code(),
        Some(ProjectErrorCode::ProjectBindingUnavailable)
    );
    assert_eq!(session.project_key(), ProjectKey::Named(record.metadata.id));
    s.finish();
}

#[test]
fn projection_groups_tabs_restores_last_tab_and_survives_restart() {
    let s = support::sandbox(
        "command::project::membership::projection_groups_tabs_restores_last_tab_and_survives_restart",
    );
    let api = RepoBuilder::new(&s, "api").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let hint = Some("cwd:/work");

    // No named project: Default only, sidebar hidden, every tab in Default.
    let mut projects = InstanceProjects::open_for_hint(&env, hint).unwrap();
    let (t1, s1) = (TabId::new(), SessionId::new());
    let tabs = vec![(t1.clone(), s1)];
    projects.record_tab_opened(s1, None);
    let p = projects.projection(&tabs, &|_| 0, &BindingAuthorizer::LocalOwner);
    assert!(!p.sidebar_visible);
    assert_eq!(p.entries.len(), 1);
    assert_eq!(p.entries[0].tabs, std::slice::from_ref(&t1));
    let first_revision = p.revision;

    // The first named project reveals the sidebar without moving tabs.
    let record = create(&store, &git, &env, "Payments", &[api.path()]);
    assert!(projects.refresh(&[s1]));
    let p = projects.projection(&tabs, &|_| 0, &BindingAuthorizer::LocalOwner);
    assert!(p.sidebar_visible);
    assert!(p.revision > first_revision);
    assert_eq!(
        p.entries[0].tabs,
        std::slice::from_ref(&t1),
        "existing tabs stay in Default"
    );
    assert_eq!(p.entries[1].id, Some(record.metadata.id));
    assert!(p.entries[1].tabs.is_empty(), "an empty project is retained");
    assert_eq!(p.entries[1].status, ProjectEntryStatus::Ready);

    // A project tab; flat identities and order are untouched.
    let (t2, s2) = (TabId::new(), SessionId::new());
    let membership = ProjectMembership {
        project_id: record.metadata.id,
        primary: record.metadata.primary_repo_id,
        subdir: None,
    };
    projects.record_tab_opened(s2, Some(membership));
    let tabs = vec![(t1.clone(), s1), (t2.clone(), s2)];
    let p = projects.projection(
        &tabs,
        &|t| u32::from(t == &t2),
        &BindingAuthorizer::LocalOwner,
    );
    assert_eq!(p.entries[1].tabs, std::slice::from_ref(&t2));
    assert_eq!(p.entries[1].attention, 1);
    assert_eq!(p.entries[0].attention, 0);
    assert_eq!(p.project_of(&t2), Some(Some(record.metadata.id)));

    // Selecting restores each project's last selected tab.
    projects.record_tab_focused(&s1);
    assert_eq!(
        projects
            .select(ProjectKey::Named(record.metadata.id), &[s1, s2])
            .unwrap(),
        Some(s2)
    );
    assert_eq!(
        projects.select(ProjectKey::Default, &[s1, s2]).unwrap(),
        Some(s1)
    );
    projects
        .select(ProjectKey::Named(record.metadata.id), &[s1, s2])
        .unwrap();
    // A project with tabs cannot be closed; closing its last tab keeps it.
    assert!(projects.close_project(record.metadata.id, true).is_err());
    projects.record_tab_closed(&s2);
    let p = projects.projection(&[(t1.clone(), s1)], &|_| 0, &BindingAuthorizer::LocalOwner);
    assert!(p.entries[1].tabs.is_empty());
    assert_eq!(p.selected, Some(record.metadata.id));
    drop(projects);

    // Restart: the inactive owner for the same hint is reclaimed; order and
    // selection return, sessions from the old process do not.
    let mut restored = InstanceProjects::open_for_hint(&env, hint).unwrap();
    assert_eq!(restored.state().open, [record.metadata.id]);
    assert_eq!(restored.state().selected, Some(record.metadata.id));
    assert!(restored.state().membership.is_empty());
    // A second live instance with the same hint gets its own owner.
    let other = InstanceProjects::open_for_hint(&env, hint).unwrap();
    assert_ne!(other.owner(), restored.owner());

    // A missing project stays listed as unavailable; it never becomes Default.
    std::fs::remove_dir_all(&record.dir).unwrap();
    restored.refresh(&[]);
    let p = restored.projection(&[], &|_| 0, &BindingAuthorizer::LocalOwner);
    assert!(matches!(
        p.entries[1].status,
        ProjectEntryStatus::Unavailable { .. }
    ));
    assert_eq!(p.entries[1].id, Some(record.metadata.id));
    restored.close_project(record.metadata.id, false).unwrap();
    assert_eq!(restored.selected(), ProjectKey::Default);
    s.finish();
}

#[test]
fn malformed_projects_are_isolated_and_labels_stay_unique() {
    let s = support::sandbox(
        "command::project::membership::malformed_projects_are_isolated_and_labels_stay_unique",
    );
    let env = support::env_snapshot(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let broken = store.projects_dir().join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("config.json"), "{ not json").unwrap();
    let mut projects = InstanceProjects::open_for_hint(&env, None).unwrap();
    let p = projects.projection(&[], &|_| 0, &BindingAuthorizer::LocalOwner);
    assert!(
        p.sidebar_visible,
        "a malformed project still reveals the sidebar"
    );
    assert_eq!(p.malformed.len(), 1);
    assert_eq!(p.malformed[0].code, ProjectErrorCode::ProjectMalformed);
    let labels = abbreviations(&["Default", "Payments", "Platform", "payroll", "P"]);
    let unique: std::collections::BTreeSet<_> = labels.iter().map(|l| l.to_lowercase()).collect();
    assert_eq!(unique.len(), labels.len(), "{labels:?}");
    assert!(labels.iter().all(|l| (1..=2).contains(&l.chars().count())));
    s.finish();
}

#[test]
fn api_session_requests_keep_default_unless_a_project_is_admitted_by_policy() {
    use awman::command::session_create::{SessionCreatePolicy, SessionCreateRequest};
    let s = support::sandbox(
        "command::project::membership::api_session_requests_keep_default_unless_a_project_is_admitted_by_policy",
    );
    let api = RepoBuilder::new(&s, "api").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let record = create(&store, &git, &env, "Payments", &[api.path()]);
    let launch_ref = ProjectLaunchRef {
        admission_token: None,
        project_id: record.metadata.id,
        primary: record.metadata.primary_repo_id,
        subdir: None,
        bindings: vec![record.metadata.primary_repo_id],
        setup_source: SetupSource::PrimaryRepo,
    };
    let root = api.path().canonicalize().unwrap();
    let allowed = SessionCreatePolicy::new(vec![root.clone()], s.tmp().join("clones"));
    let denied = SessionCreatePolicy::new(vec![], s.tmp().join("clones"));
    // Legacy request: Default, exactly as before.
    let legacy = SessionCreateRequest {
        workdir: Some(root.display().to_string()),
        ..Default::default()
    };
    assert!(legacy.validate(&allowed, &git).unwrap().project.is_none());
    // A project reference never silently becomes a Default session.
    let request = SessionCreateRequest {
        project: Some(launch_ref.clone()),
        ..Default::default()
    };
    assert!(request.validate(&allowed, &git).is_err());
    let plan = request.validate_project(&allowed, &git, &env).unwrap();
    let admitted = plan.project.as_ref().unwrap();
    assert_eq!(admitted.pin.project_id, record.metadata.id);
    assert_eq!(plan.resolved_workdir, root);
    assert!(plan.mount_authority.as_ref().unwrap().is_policy_granted());
    // Bindings outside the worker policy, mixed fields and mismatched
    // binding sets are refused.
    assert_eq!(
        request
            .validate_project(&denied, &git, &env)
            .unwrap_err()
            .project_code(),
        Some(ProjectErrorCode::ProjectBindingUnauthorized)
    );
    let mixed = SessionCreateRequest {
        project: Some(launch_ref.clone()),
        workdir: Some(root.display().to_string()),
        ..Default::default()
    };
    assert!(mixed.validate_project(&allowed, &git, &env).is_err());
    // Security review L2 / behaviour review F07: target admission tokens are
    // not issued here, so a supplied (forged or empty) token is refused.
    for token in ["forged", ""] {
        let mut tokened = launch_ref.clone();
        tokened.admission_token = Some(token.into());
        let request = SessionCreateRequest {
            project: Some(tokened),
            ..Default::default()
        };
        assert_eq!(
            request
                .validate_project(&allowed, &git, &env)
                .unwrap_err()
                .project_code(),
            Some(ProjectErrorCode::ProjectJobAdmissionRequired)
        );
    }
    let mut other = launch_ref;
    other.bindings = vec![RepoBindingId::new()];
    let mismatch = SessionCreateRequest {
        project: Some(other),
        ..Default::default()
    };
    assert_eq!(
        mismatch
            .validate_project(&allowed, &git, &env)
            .unwrap_err()
            .project_code(),
        Some(ProjectErrorCode::ProjectRemoteMismatch)
    );
    s.finish();
}
