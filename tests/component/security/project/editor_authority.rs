//! Owner-only editor content, observer and API-key denial (WI 0118).
//!
//! Sandboxes are named `security::project::editor_authority::<test name>`.
//!
//! A non-owner's batch save cannot carry owner-only configuration, approval
//! or deletion; observers mutate nothing; non-owner reads are filtered; and
//! the action projection offers nothing the operation would refuse.
use crate::support;
use awman::command::project::approval_diff::ApprovalReview;
use awman::command::project::editor::{candidate_from_baseline, ProjectEditor};
use awman::command::project::ops::*;
use awman::command::project::session::BindingAuthorizer;
use awman::command::session_create::SessionCreatePolicy;
use awman::data::config::EnvSnapshot;
use awman::data::project::ProjectErrorCode;
use awman::data::project::*;
use awman::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;
use awman_test_support::TestSandbox;
use std::path::PathBuf;

struct Fixture {
    s: TestSandbox,
    env: EnvSnapshot,
    git: GitEngine,
    store: ProjectStore,
    roots: Vec<PathBuf>,
    /// An API worker policy that admits every binding of the project.
    policy: SessionCreatePolicy,
    record: ProjectRecord,
}

impl Fixture {
    fn new(id: &'static str) -> Self {
        let s = support::sandbox(id);
        let api = RepoBuilder::new(&s, "api")
            .init()
            .path()
            .canonicalize()
            .unwrap();
        let web = RepoBuilder::new(&s, "web")
            .init()
            .path()
            .canonicalize()
            .unwrap();
        let env = support::env_snapshot(&s);
        let git = GitEngine::with_env(env.clone());
        let store = ProjectStore::from_env(&env).unwrap();
        let record = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner)
            .create(&ProjectDraft {
                name: "Shop".into(),
                repos: [&api, &web]
                    .into_iter()
                    .map(|p| RepoDraft {
                        slug: None,
                        source: RepoDraftSource::Local { path: p.clone() },
                        mount_scope: None,
                    })
                    .collect(),
                primary: 0,
                setup_source: SetupSource::PrimaryRepo,
                default_agent: None,
            })
            .unwrap()
            .record;
        let policy =
            SessionCreatePolicy::new(vec![api.clone(), web.clone()], s.work().join("clones"));
        Self {
            s,
            env,
            git,
            store,
            roots: vec![api, web],
            policy,
            record,
        }
    }
    fn ops<'a>(&'a self, authorizer: BindingAuthorizer<'a>) -> ProjectOperations<'a> {
        ProjectOperations::new(&self.store, &self.git, &self.env, authorizer)
    }
    /// A non-owner that may see every binding: an API key under a worker
    /// policy that admits them all.
    fn api_key(&self) -> ProjectOperations<'_> {
        self.ops(BindingAuthorizer::ApiPolicy {
            policy: &self.policy,
            git: &self.git,
        })
    }
    fn bytes(&self) -> String {
        std::fs::read_to_string(&self.record.config_path).unwrap()
    }
    fn id(&self) -> ProjectId {
        self.record.metadata.id
    }
}

#[test]
fn an_api_key_cannot_smuggle_owner_only_config_through_a_metadata_save() {
    let f = Fixture::new(
        "security::project::editor_authority::an_api_key_cannot_smuggle_owner_only_config_through_a_metadata_save",
    );
    let ops = f.api_key();
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(f.id()).unwrap();
    // An API key reads no project configuration and no host project folder.
    assert!(baseline.config.is_empty());
    assert_eq!(baseline.project_dir, HIDDEN_PATH);
    assert!(baseline
        .actions
        .is_available(ProjectManagementAction::EditMetadata));
    for action in [
        ProjectManagementAction::EditConfig,
        ProjectManagementAction::Approve,
        ProjectManagementAction::Delete,
    ] {
        assert!(!baseline.actions.is_available(action), "{action:?}");
    }
    assert_eq!(
        baseline
            .actions
            .get(ProjectManagementAction::Delete)
            .unwrap()
            .unavailable,
        Some(ProjectActionUnavailable::OwnerOnly)
    );

    let mut draft = candidate_from_baseline(&baseline);
    draft.metadata.name = "Renamed".into();
    draft.config.push(CandidateConfigChange::Set {
        key: "agents.default".into(),
        value: "codex".into(),
    });
    let before = f.bytes();
    let ProjectBatchSave::Refused { issues, .. } = editor.save(f.id(), &draft).unwrap() else {
        panic!("refused");
    };
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, ProjectErrorCode::ProjectOwnerOnly);
    assert_eq!(issues[0].field, ProjectEditorField::Authority);
    assert_eq!(
        f.bytes(),
        before,
        "neither the metadata nor the config part was applied"
    );
    let preview = editor.preview(f.id(), &draft).unwrap();
    assert!(!preview.ok);

    // The same metadata edit without config is within its authority.
    draft.config.clear();
    assert!(editor.save(f.id(), &draft).unwrap().is_saved());
    assert_eq!(
        f.store.find(f.id()).unwrap().metadata.name.as_str(),
        "Renamed"
    );
}

#[test]
fn api_keys_cannot_approve_delete_or_read_the_approval_review() {
    let f = Fixture::new(
        "security::project::editor_authority::api_keys_cannot_approve_delete_or_read_the_approval_review",
    );
    // An API worker session, and an API-key engine frontend (no roots).
    let callers = [f.api_key(), f.ops(BindingAuthorizer::ApiKeyFrontend)];
    for ops in &callers {
        let revision = f.store.find(f.id()).unwrap().revision;
        let err = ops.approve(f.id(), &revision).unwrap_err();
        assert_eq!(err.code, ProjectErrorCode::ProjectBindingUnauthorized);
        let err = ops.delete(f.id(), &revision).unwrap_err();
        assert_eq!(err.code, ProjectErrorCode::ProjectBindingUnauthorized);
        let err = ApprovalReview::new(ops).review(f.id()).unwrap_err();
        assert_eq!(err.code, ProjectErrorCode::ProjectBindingUnauthorized);
        match ProjectEditor::new(ops).open(f.id()) {
            Ok(baseline) => {
                assert!(!baseline
                    .actions
                    .is_available(ProjectManagementAction::Approve));
                assert!(!baseline
                    .actions
                    .is_available(ProjectManagementAction::Delete));
            }
            // A caller that may see no binding cannot even find the project.
            Err(err) => assert_eq!(err.code, ProjectErrorCode::ProjectNotFound),
        }
    }
    assert!(f.record.dir.is_dir());
}

#[test]
fn observers_read_filtered_state_and_mutate_nothing() {
    let f = Fixture::new(
        "security::project::editor_authority::observers_read_filtered_state_and_mutate_nothing",
    );
    let ops = f.ops(BindingAuthorizer::LocalOwner).as_observer(true);
    let editor = ProjectEditor::new(&ops);
    let baseline = editor.open(f.id()).unwrap();
    assert!(baseline.read_only);
    let available: Vec<_> = baseline
        .actions
        .actions
        .iter()
        .filter(|a| a.is_available())
        .map(|a| a.action)
        .collect();
    assert_eq!(available, [ProjectManagementAction::OpenEditor]);
    let mut draft = candidate_from_baseline(&baseline);
    draft.metadata.name = "Observed".into();
    let ProjectBatchSave::Refused { issues, .. } = editor.save(f.id(), &draft).unwrap() else {
        panic!("refused");
    };
    assert_eq!(issues[0].code, ProjectErrorCode::ProjectObserverForbidden);
    let revision = f.store.find(f.id()).unwrap().revision;
    for err in [
        ops.approve(f.id(), &revision).unwrap_err(),
        ops.delete(f.id(), &revision).unwrap_err(),
        ops.edit(
            f.id(),
            &revision,
            ProjectEdit::Rename {
                name: "Observed".into(),
            },
        )
        .unwrap_err(),
    ] {
        assert_eq!(err.code, ProjectErrorCode::ProjectObserverForbidden);
    }
    assert_eq!(f.store.find(f.id()).unwrap().metadata.name.as_str(), "Shop");
}

#[test]
fn a_caller_that_cannot_see_every_binding_cannot_find_or_edit_the_project() {
    let f = Fixture::new(
        "security::project::editor_authority::a_caller_that_cannot_see_every_binding_cannot_find_or_edit_the_project",
    );
    let only_api = SessionCreatePolicy::new(vec![f.roots[0].clone()], f.s.work().join("clones"));
    let ops = f.ops(BindingAuthorizer::ApiPolicy {
        policy: &only_api,
        git: &f.git,
    });
    assert!(ops.list().projects.is_empty());
    let editor = ProjectEditor::new(&ops);
    assert_eq!(
        editor.open(f.id()).unwrap_err().code,
        ProjectErrorCode::ProjectNotFound
    );
    let owner = f.ops(BindingAuthorizer::LocalOwner);
    let draft = candidate_from_baseline(&ProjectEditor::new(&owner).open(f.id()).unwrap());
    assert_eq!(
        editor.save(f.id(), &draft).unwrap_err().code,
        ProjectErrorCode::ProjectNotFound
    );
    assert_eq!(
        editor.preview(f.id(), &draft).unwrap_err().code,
        ProjectErrorCode::ProjectNotFound
    );
}
