//! Project creation, validation, cancellation and revision-checked edits
//! through `ProjectOperations` (WI 0045 §11.1), over private repos/homes.
use crate::support;
use awman::command::project::ops::*;
use awman::command::project::session::BindingAuthorizer;
use awman::data::config::EnvSnapshot;
use awman::data::frontend_protocol::{ProjectDraftWire, RepoDraftSourceWire, RepoDraftWire};
use awman::data::project::ProjectErrorCode;
use awman::data::project::*;
use awman::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;
use std::path::{Path, PathBuf};

fn local(path: &Path) -> RepoDraft {
    RepoDraft {
        slug: None,
        source: RepoDraftSource::Local {
            path: path.to_path_buf(),
        },
        mount_scope: None,
    }
}
fn draft(name: &str, repos: Vec<RepoDraft>) -> ProjectDraft {
    ProjectDraft {
        name: name.into(),
        repos,
        primary: 0,
        setup_source: SetupSource::PrimaryRepo,
        default_agent: None,
    }
}
fn codes(v: &ProjectValidation) -> Vec<ProjectErrorCode> {
    v.issues.iter().map(|i| i.code).collect()
}

#[test]
fn project_owned_creation_saves_the_chosen_default_agent() {
    let s = support::sandbox(
        "command::project::ops::project_owned_creation_saves_the_chosen_default_agent",
    );
    let api = RepoBuilder::new(&s, "api").init();
    let f = Fixture::new(&s);
    let mut d = draft("Payments", vec![local(api.path())]);
    d.setup_source = SetupSource::Project;
    d.default_agent = Some("codex".into());
    let repo_config = api.path().join(".awman/config.json");
    std::fs::create_dir_all(repo_config.parent().unwrap()).unwrap();
    std::fs::write(&repo_config, r#"{"agent":"claude"}"#).unwrap();
    let validation = f.ops().validate(&d);
    assert!(!validation.ok);
    assert!(codes(&validation).contains(&ProjectErrorCode::ProjectRepoConfigInvalid));
    assert!(validation.issues.iter().any(|issue| {
        issue
            .message
            .replace('\\', "/")
            .contains(".awman/config.json")
            && issue.message.contains("agents.default")
    }));
    std::fs::remove_file(&repo_config).unwrap();
    assert!(f.ops().validate(&d).ok);
    let created = f.ops().create(&d).unwrap();
    assert_eq!(
        created
            .record
            .settings
            .agents
            .as_ref()
            .and_then(|a| a.default.as_deref()),
        Some("codex")
    );
    let saved = std::fs::read_to_string(&created.record.config_path).unwrap();
    assert!(saved.contains("\"default\": \"codex\""));
    d.setup_source = SetupSource::PrimaryRepo;
    assert!(codes(&f.ops().validate(&d)).contains(&ProjectErrorCode::ProjectDefaultAgentScope));
    d.setup_source = SetupSource::Project;
    d.default_agent = Some("bad agent".into());
    assert!(codes(&f.ops().validate(&d)).contains(&ProjectErrorCode::ProjectDefaultAgentInvalid));
    // The refusal keeps the issue's own code, not a generic `project_invalid`.
    assert_eq!(
        f.ops().create(&d).unwrap_err().code,
        ProjectErrorCode::ProjectDefaultAgentInvalid
    );
    s.finish();
}
/// Everything in the projects folder except awman's own lock directory.
fn project_entries(store: &ProjectStore) -> Vec<PathBuf> {
    std::fs::read_dir(store.projects_dir())
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.file_name().is_some_and(|n| n != ".locks"))
                .collect()
        })
        .unwrap_or_default()
}

struct Fixture {
    env: EnvSnapshot,
    git: GitEngine,
    store: ProjectStore,
}
impl Fixture {
    fn new(s: &awman_test_support::TestSandbox) -> Self {
        let env = support::env_snapshot(s);
        Self {
            git: GitEngine::with_env(env.clone()),
            store: ProjectStore::from_env(&env).unwrap(),
            env,
        }
    }
    fn ops(&self) -> ProjectOperations<'_> {
        ProjectOperations::new(
            &self.store,
            &self.git,
            &self.env,
            BindingAuthorizer::LocalOwner,
        )
    }
}

#[test]
fn two_repo_creation_previews_every_binding_and_cancel_leaves_nothing() {
    let s = support::sandbox(
        "command::project::ops::two_repo_creation_previews_every_binding_and_cancel_leaves_nothing",
    );
    let api = RepoBuilder::new(&s, "api")
        .file("Cargo.toml", "[package]")
        .init();
    let web = RepoBuilder::new(&s, "web")
        .file("package.json", "{}")
        .init();
    let f = Fixture::new(&s);
    let ops = f.ops();
    let d = draft("Payments", vec![local(api.path()), local(web.path())]);
    let v = ops.validate(&d);
    assert!(v.ok, "{:?}", v.issues);
    let preview = v.preview.as_ref().unwrap();
    let slugs: Vec<_> = preview.repos.iter().map(|r| r.slug.as_str()).collect();
    assert_eq!(slugs, ["api", "web"]);
    assert_eq!(preview.repos[1].guest_path, "/workspace/repos/web");
    assert!(preview
        .repos
        .iter()
        .all(|r| r.is_git && r.mount_scope == BindingMountScope::GitRoot));
    assert!(preview.repos[0].is_primary && !preview.repos[1].is_primary);
    assert_eq!(
        preview.setup_origin,
        api.path().canonicalize().unwrap().display().to_string()
    );
    // No repo setup exists: the primary cannot supply it, so project-owned
    // setup is offered; the refresh audit only belongs to project-owned mode.
    assert!(preview.offer_project_setup);
    assert!(!preview.offer_refresh_audit);
    assert!(preview
        .project_dir
        .starts_with(&s.awman_home().display().to_string()));
    // Validation is the wizard's cancel point: nothing was written.
    assert!(project_entries(&f.store).is_empty());

    let created = ops.create(&d).unwrap();
    assert_eq!(created.record.status, ProjectStatus::Ready);
    assert_eq!(created.record.metadata.repos.len(), 2);
    assert_eq!(
        created.record.metadata.setup_source,
        SetupSource::PrimaryRepo
    );
    assert_eq!(
        created.record.metadata.primary_repo_id,
        created.record.metadata.repos[0].id
    );
    let list = ops.list();
    assert_eq!(list.projects.len(), 1);
    let wire = list.to_wire(&BindingAuthorizer::LocalOwner);
    assert_eq!(wire.projects[0].name, "Payments");
    assert_eq!(wire.projects[0].repos.len(), 2);
    // Same name again (case-insensitively): refused, nothing else written.
    let again = ops
        .create(&draft("payments", vec![local(web.path())]))
        .unwrap_err();
    assert_eq!(again.code, ProjectErrorCode::ProjectNameConflict);
    assert_eq!(project_entries(&f.store).len(), 1);
    s.finish();
}

#[test]
fn overlapping_nested_symlinked_and_protected_roots_are_all_reported() {
    let s = support::sandbox(
        "command::project::ops::overlapping_nested_symlinked_and_protected_roots_are_all_reported",
    );
    let api = RepoBuilder::new(&s, "api").file("src/lib.rs", "").init();
    let f = Fixture::new(&s);
    let ops = f.ops();
    #[cfg(unix)]
    let alias = s.work().join("api-alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(api.path(), &alias).unwrap();
    #[cfg(windows)]
    let alias = api.path().to_path_buf();
    let mut nested = local(&api.path().join("src"));
    nested.mount_scope = Some(BindingMountScope::Directory);
    let mut first = local(api.path());
    first.slug = Some("api".into());
    let mut dup_slug = local(&s.work());
    dup_slug.slug = Some("api".into());
    let d = draft(
        "  ",
        vec![
            first,
            local(&alias),
            nested,
            local(&api.path().join("src")),
            local(&s.awman_home()),
            dup_slug,
        ],
    );
    std::fs::create_dir_all(s.awman_home()).unwrap();
    let v = ops.validate(&d);
    assert!(!v.ok);
    let c = codes(&v);
    for expected in [
        ProjectErrorCode::ProjectNameInvalid,
        ProjectErrorCode::ProjectBindingOverlap,
        ProjectErrorCode::ProjectMountScopeRequired,
        ProjectErrorCode::ProjectBindingUnauthorized,
        ProjectErrorCode::ProjectSlugConflict,
    ] {
        assert!(c.contains(&expected), "missing {expected} in {c:?}");
    }
    // The alias is reported against its own row.
    assert!(v
        .issues
        .iter()
        .any(|i| i.code == ProjectErrorCode::ProjectBindingOverlap
            && matches!(i.field, ProjectField::Repo(1))));
    // Every problem is reported together, and creation writes nothing.
    let error = ops.create(&d).unwrap_err();
    assert!(error.issues.len() >= 5, "{:?}", error.issues);
    assert!(project_entries(&f.store).is_empty());
    // A reserved name is refused as well.
    let v = ops.validate(&draft("Default", vec![local(api.path())]));
    assert!(codes(&v).contains(&ProjectErrorCode::ProjectNameInvalid));
    s.finish();
}

#[test]
fn stale_revisions_conflict_and_edits_reauthorize_the_whole_result() {
    let s = support::sandbox(
        "command::project::ops::stale_revisions_conflict_and_edits_reauthorize_the_whole_result",
    );
    let api = RepoBuilder::new(&s, "api").init();
    let web = RepoBuilder::new(&s, "web").init();
    let f = Fixture::new(&s);
    let ops = f.ops();
    let created = ops
        .create(&draft("Payments", vec![local(api.path())]))
        .unwrap()
        .record;
    let id = created.metadata.id;
    let renamed = ops
        .edit(
            id,
            &created.revision,
            ProjectEdit::Rename {
                name: "Billing".into(),
            },
        )
        .unwrap()
        .record;
    assert_eq!(renamed.metadata.name.as_str(), "Billing");
    assert_eq!(
        renamed.dir_name, created.dir_name,
        "renames never move the folder"
    );
    assert_eq!(renamed.status, ProjectStatus::Ready);
    // The old revision is stale now.
    let stale = ops
        .edit(
            id,
            &created.revision,
            ProjectEdit::Rename { name: "X".into() },
        )
        .unwrap_err();
    assert_eq!(stale.code, ProjectErrorCode::ProjectRevisionConflict);
    assert_eq!(stale.http_status(), 409);
    // Nested root under an existing binding: refused before writing.
    let mut nested = local(&api.path().join("."));
    nested.mount_scope = Some(BindingMountScope::Directory);
    let overlap = ops
        .edit(id, &renamed.revision, ProjectEdit::AddRepo { repo: nested })
        .unwrap_err();
    assert_eq!(overlap.code, ProjectErrorCode::ProjectBindingOverlap);
    assert_eq!(f.store.find(id).unwrap().revision, renamed.revision);
    let added = ops
        .edit(
            id,
            &renamed.revision,
            ProjectEdit::AddRepo {
                repo: local(web.path()),
            },
        )
        .unwrap()
        .record;
    let web_id = added.metadata.binding_by_slug("web").unwrap().id;
    let primary_removal = ops
        .edit(
            id,
            &added.revision,
            ProjectEdit::RemoveRepo {
                repo: added.metadata.primary_repo_id,
            },
        )
        .unwrap_err();
    assert_eq!(
        primary_removal.code,
        ProjectErrorCode::ProjectPrimaryRequired
    );
    let switched = ops
        .edit(
            id,
            &added.revision,
            ProjectEdit::SetPrimary { repo: web_id },
        )
        .unwrap()
        .record;
    assert_eq!(switched.metadata.primary_repo_id, web_id);
    let owned = ops
        .edit(
            id,
            &switched.revision,
            ProjectEdit::SetSetupSource {
                source: SetupSource::Project,
            },
        )
        .unwrap()
        .record;
    assert_eq!(owned.metadata.setup_source, SetupSource::Project);
    // An API key whose worker policy admits only the web repository cannot
    // approve, and cannot edit a project with a binding outside its policy.
    let web_policy = awman::command::session_create::SessionCreatePolicy::new(
        vec![web.path().canonicalize().unwrap()],
        s.work().join("clones"),
    );
    let web_ops = ProjectOperations::new(
        &f.store,
        &f.git,
        &f.env,
        BindingAuthorizer::ApiPolicy {
            policy: &web_policy,
            git: &f.git,
        },
    );
    assert_eq!(
        web_ops.approve(id, &owned.revision).unwrap_err().code,
        ProjectErrorCode::ProjectBindingUnauthorized
    );
    assert_eq!(
        web_ops
            .edit(
                id,
                &owned.revision,
                ProjectEdit::Rename { name: "Y".into() }
            )
            .unwrap_err()
            .code,
        ProjectErrorCode::ProjectBindingUnauthorized,
        "the api binding is outside this API key's policy"
    );
    // Security review M6: a caller other than the local owner does not see a
    // project it could not bind, nor the awman home, and validation is not
    // an oracle for paths outside its directories.
    assert!(web_ops.list().projects.is_empty());
    assert!(web_ops
        .list()
        .to_wire(web_ops.authorizer())
        .malformed
        .is_empty());
    assert_eq!(
        web_ops.show(id).unwrap_err().code,
        ProjectErrorCode::ProjectNotFound
    );
    let elsewhere = s.work().join("elsewhere-secret");
    for path in [elsewhere.clone(), web.path().join("../elsewhere-secret")] {
        let validation = web_ops.validate(&draft("Probe", vec![local(&path)]));
        assert_eq!(
            codes(&validation),
            [ProjectErrorCode::ProjectBindingUnauthorized]
        );
        assert!(
            validation
                .issues
                .iter()
                .all(|i| !i.message.contains("elsewhere-secret")),
            "{:?}",
            validation.issues
        );
    }
    let owner_view = ops.show(id).unwrap().to_wire(ops.authorizer());
    assert_ne!(
        owner_view.project_dir,
        awman::command::project::ops::HIDDEN_PATH
    );
    let both_policy = awman::command::session_create::SessionCreatePolicy::new(
        vec![
            api.path().canonicalize().unwrap(),
            web.path().canonicalize().unwrap(),
        ],
        s.work().join("clones"),
    );
    let both = ProjectOperations::new(
        &f.store,
        &f.git,
        &f.env,
        BindingAuthorizer::ApiPolicy {
            policy: &both_policy,
            git: &f.git,
        },
    );
    assert_eq!(
        both.show(id)
            .unwrap()
            .to_wire(both.authorizer())
            .project_dir,
        awman::command::project::ops::HIDDEN_PATH
    );
    // Delete checks the revision and keeps bound repositories.
    assert_eq!(
        ops.delete(id, &created.revision).unwrap_err().code,
        ProjectErrorCode::ProjectRevisionConflict
    );
    ops.delete(id, &owned.revision).unwrap();
    assert!(api.path().is_dir() && web.path().is_dir());
    assert!(ops.list().projects.is_empty());
    s.finish();
}

#[test]
fn wire_drafts_round_trip_and_keep_the_wizard_input() {
    let s =
        support::sandbox("command::project::ops::wire_drafts_round_trip_and_keep_the_wizard_input");
    let api = RepoBuilder::new(&s, "api").init();
    let f = Fixture::new(&s);
    let wire = ProjectDraftWire {
        name: "".into(),
        repos: vec![RepoDraftWire {
            slug: Some("Bad Slug".into()),
            source: RepoDraftSourceWire::Local {
                path: api.path().to_path_buf(),
            },
            mount_scope: None,
        }],
        primary: 3,
        setup_source: SetupSource::Project,
        default_agent: None,
    };
    let text = serde_json::to_string(&wire).unwrap();
    let decoded: ProjectDraftWire = serde_json::from_str(&text).unwrap();
    assert_eq!(decoded, wire);
    let error = f.ops().create(&decoded.into()).unwrap_err();
    let result = serde_json::to_value(error.to_result()).unwrap();
    assert_eq!(result["status"], "error");
    let fields: Vec<_> = result["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["field"]["field"].as_str().unwrap().to_string())
        .collect();
    assert!(
        fields.contains(&"name".into())
            && fields.contains(&"primary".into())
            && fields.contains(&"slug".into()),
        "{result}"
    );
    assert!(project_entries(&f.store).is_empty());
    s.finish();
}
