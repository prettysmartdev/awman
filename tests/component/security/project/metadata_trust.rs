//! Agent-editable project metadata never grants access by itself
//! (WI 0045 D3, §22.2): an edited `project` section makes the project
//! unavailable until the local owner re-authorizes every binding.
use crate::support;
use awman::command::project::ops::*;
use awman::command::project::session::{BindingAuthorizer, ProjectSessionBinder};
use awman::data::project::ProjectErrorCode;
use awman::data::project::*;
use awman::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;

#[test]
fn edited_metadata_needs_local_owner_approval_and_cannot_add_protected_roots() {
    let s = support::sandbox(
        "security::project::metadata_trust::edited_metadata_needs_local_owner_approval_and_cannot_add_protected_roots",
    );
    let api = RepoBuilder::new(&s, "api").init();
    let other = RepoBuilder::new(&s, "other").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let ops = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner);
    let record = ops
        .create(&ProjectDraft {
            name: "Payments".into(),
            repos: vec![RepoDraft {
                slug: None,
                source: RepoDraftSource::Local {
                    path: api.path().to_path_buf(),
                },
                mount_scope: None,
            }],
            primary: 0,
            setup_source: SetupSource::PrimaryRepo,
            default_agent: None,
        })
        .unwrap()
        .record;
    let id = record.metadata.id;
    let binder = ProjectSessionBinder::new(&store, &git).with_env(&env);
    let membership = ProjectMembership {
        project_id: id,
        primary: record.metadata.primary_repo_id,
        subdir: None,
    };
    binder
        .resolve_pin(&membership, &BindingAuthorizer::LocalOwner)
        .unwrap();

    // An agent with the setup mount rewrites config.json and adds a binding
    // to the user's credential directory.
    let ssh = s.home().join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record.config_path).unwrap()).unwrap();
    doc["project"]["repos"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": RepoBindingId::new(),
            "slug": "keys",
            "source": {"kind": "local", "root": ssh.canonicalize().unwrap()},
            "mountScope": "directory"
        }));
    std::fs::write(
        &record.config_path,
        serde_json::to_vec_pretty(&doc).unwrap(),
    )
    .unwrap();
    let edited = store.find(id).unwrap();
    assert_eq!(edited.status, ProjectStatus::NeedsApproval);

    // Not launchable, not editable, and no innocent edit can bless it.
    let refused = binder
        .resolve_pin(&membership, &BindingAuthorizer::LocalOwner)
        .unwrap_err();
    assert_eq!(
        refused.project_code(),
        Some(ProjectErrorCode::ProjectNeedsApproval)
    );
    assert_eq!(
        ops.edit(
            id,
            &edited.revision,
            ProjectEdit::Rename { name: "X".into() }
        )
        .unwrap_err()
        .code,
        ProjectErrorCode::ProjectNeedsApproval
    );
    // A browser primary may never approve.
    let roots = [api.path().to_path_buf(), ssh.clone()];
    let web = ProjectOperations::new(
        &store,
        &git,
        &env,
        BindingAuthorizer::LaunchContext { roots: &roots },
    );
    assert_eq!(
        web.approve(id, &edited.revision).unwrap_err().code,
        ProjectErrorCode::ProjectBindingUnauthorized
    );
    // The local owner's approval re-validates every binding: the protected
    // root is refused and the project stays unavailable.
    let error = ops.approve(id, &edited.revision).unwrap_err();
    assert_eq!(
        error.code,
        ProjectErrorCode::ProjectBindingUnauthorized,
        "{}",
        error.message
    );
    assert_eq!(store.find(id).unwrap().status, ProjectStatus::NeedsApproval);

    // A legitimate external edit (another ordinary repository) is
    // approvable after review, and pins again.
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record.config_path).unwrap()).unwrap();
    let repos = doc["project"]["repos"].as_array_mut().unwrap();
    repos.pop();
    repos.push(serde_json::json!({
        "id": RepoBindingId::new(),
        "slug": "other",
        "source": {"kind": "local", "root": other.path().canonicalize().unwrap()},
        "mountScope": "gitRoot"
    }));
    std::fs::write(
        &record.config_path,
        serde_json::to_vec_pretty(&doc).unwrap(),
    )
    .unwrap();
    let pending = store.find(id).unwrap();
    assert_eq!(pending.status, ProjectStatus::NeedsApproval);
    let approved = ops.approve(id, &pending.revision).unwrap().record;
    assert_eq!(approved.status, ProjectStatus::Ready);
    let (pin, _) = binder
        .resolve_pin(&membership, &BindingAuthorizer::LocalOwner)
        .unwrap();
    assert_eq!(pin.bindings.len(), 2);
    s.finish();
}
