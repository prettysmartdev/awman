//! The private approved baseline and the atomic batch-save write (WI 0118).
//!
//! Sandboxes are named `data::project::approval_baseline::<test name>`.
use crate::support;
use awman::command::project::ops::*;
use awman::command::project::session::BindingAuthorizer;
use awman::data::project::approval::{ApprovedBaseline, ProjectApprovalStore};
use awman::data::project::editor::{CandidateConfigChange, ProjectBatchSave};
use awman::data::project::*;
use awman::engine::git::GitEngine;
use awman_test_support::fixtures::RepoBuilder;
use serde_json::Value;

fn create(
    store: &ProjectStore,
    git: &GitEngine,
    env: &awman::data::config::EnvSnapshot,
    path: &std::path::Path,
) -> ProjectRecord {
    ProjectOperations::new(store, git, env, BindingAuthorizer::LocalOwner)
        .create(&ProjectDraft {
            name: "Shop".into(),
            repos: vec![RepoDraft {
                slug: None,
                source: RepoDraftSource::Local {
                    path: path.to_path_buf(),
                },
                mount_scope: None,
            }],
            primary: 0,
            setup_source: SetupSource::PrimaryRepo,
            default_agent: None,
        })
        .unwrap()
        .record
}

#[test]
fn approval_records_canonical_bytes_that_rehash_to_the_digest_and_refuses_damage() {
    let s = support::sandbox(
        "data::project::approval_baseline::approval_records_canonical_bytes_that_rehash_to_the_digest_and_refuses_damage",
    );
    let repo = RepoBuilder::new(&s, "api").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let record = create(&store, &git, &env, repo.path());
    let approvals = ProjectApprovalStore::from_env(&env).unwrap();
    let Some(ApprovedBaseline::Recorded { metadata, digest }) =
        approvals.approved_baseline(record.metadata.id).unwrap()
    else {
        panic!("a recorded baseline");
    };
    assert_eq!(*metadata, record.metadata);
    assert_eq!(digest, record.metadata.digest());
    assert_eq!(
        awman::data::fs::hash::sha256_hex(record.metadata.canonical_bytes()),
        digest
    );

    // A baseline whose bytes no longer hash to the digest yields no
    // baseline (and so no diff), never a guessed one.
    let path = awman::data::fs::data_paths::data_home(&env)
        .unwrap()
        .join("project-approvals.json");
    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let entry = &mut doc["records"][record.metadata.id.to_string()];
    let tampered = entry["baseline"].as_str().unwrap().replace("Shop", "Shoq");
    entry["baseline"] = Value::String(tampered);
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();
    assert!(approvals.approved_baseline(record.metadata.id).is_err());
    // The digest itself still approves the unchanged metadata.
    assert_eq!(
        store.find(record.metadata.id).unwrap().status,
        ProjectStatus::Ready
    );
    s.finish();
}

#[test]
fn a_save_whose_approval_fails_restores_the_exact_previous_bytes() {
    let s = support::sandbox(
        "data::project::approval_baseline::a_save_whose_approval_fails_restores_the_exact_previous_bytes",
    );
    let repo = RepoBuilder::new(&s, "api").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let record = create(&store, &git, &env, repo.path());
    let before = std::fs::read(&record.config_path).unwrap();
    let digest = ProjectApprovalStore::from_env(&env)
        .unwrap()
        .approved_digest(record.metadata.id)
        .unwrap();

    let mut file = record.settings.clone();
    file.project.as_mut().unwrap().name = ProjectName::parse("Store").unwrap();
    let refused = store.save_candidate(record.metadata.id, &record.revision, &file, &mut |_| {
        Err(ProjectStoreError::NeedsApproval(
            "authorization refused".into(),
        ))
    });
    assert!(matches!(refused, Err(ProjectStoreError::NeedsApproval(_))));
    assert_eq!(std::fs::read(&record.config_path).unwrap(), before);
    let after = store.find(record.metadata.id).unwrap();
    assert_eq!(after.revision, record.revision);
    assert_eq!(after.status, ProjectStatus::Ready);
    assert_eq!(
        ProjectApprovalStore::from_env(&env)
            .unwrap()
            .approved_digest(record.metadata.id)
            .unwrap(),
        digest
    );

    // A stale expected revision is refused before anything is written.
    let stale = ProjectRevision::of_bytes(b"stale");
    let conflict = store.save_candidate(record.metadata.id, &stale, &file, &mut |_| {
        panic!("never authorized for a stale revision")
    });
    assert!(matches!(
        conflict,
        Err(ProjectStoreError::RevisionConflict { .. })
    ));
    assert_eq!(std::fs::read(&record.config_path).unwrap(), before);
    s.finish();
}

/// Review finding (batch save visibility): the candidate is authorized in
/// memory before publication, so a reader during authorization still sees
/// the original file, and a settings-only save leaves approval untouched.
#[test]
fn a_candidate_is_never_visible_before_its_authorization_completes() {
    let s = support::sandbox(
        "data::project::approval_baseline::a_candidate_is_never_visible_before_its_authorization_completes",
    );
    let repo = RepoBuilder::new(&s, "api").init();
    let env = support::env_snapshot(&s);
    let git = GitEngine::with_env(env.clone());
    let store = ProjectStore::from_env(&env).unwrap();
    let record = create(&store, &git, &env, repo.path());
    let before = std::fs::read(&record.config_path).unwrap();
    let approvals_path = awman::data::fs::data_paths::data_home(&env)
        .unwrap()
        .join("project-approvals.json");
    let approvals_before = std::fs::read(&approvals_path).unwrap();

    let mut file = record.settings.clone();
    file.agents.get_or_insert_with(Default::default).default = Some("codex".into());
    let mut observed = None;
    let refused = store.save_candidate(
        record.metadata.id,
        &record.revision,
        &file,
        &mut |candidate| {
            let seen = store.find(record.metadata.id).unwrap();
            observed = Some((
                std::fs::read(&record.config_path).unwrap() == before,
                seen.revision == record.revision,
                candidate.revision != record.revision,
            ));
            Err(ProjectStoreError::NeedsApproval("refused".into()))
        },
    );
    assert!(refused.is_err());
    assert_eq!(observed, Some((true, true, true)));
    assert_eq!(std::fs::read(&record.config_path).unwrap(), before);

    // An authorized settings-only save publishes once and does not rewrite
    // the approval record.
    let ops = ProjectOperations::new(&store, &git, &env, BindingAuthorizer::LocalOwner);
    let editor = awman::command::project::editor::ProjectEditor::new(&ops);
    let mut draft = awman::command::project::editor::candidate_from_baseline(
        &editor.open(record.metadata.id).unwrap(),
    );
    draft.config.push(CandidateConfigChange::Set {
        key: "agents.default".into(),
        value: "codex".into(),
    });
    assert!(matches!(
        editor.save(record.metadata.id, &draft).unwrap(),
        ProjectBatchSave::Saved { .. }
    ));
    let saved = store.find(record.metadata.id).unwrap();
    assert_eq!(saved.status, ProjectStatus::Ready);
    assert_eq!(
        saved
            .settings
            .agents
            .as_ref()
            .and_then(|a| a.default.as_deref()),
        Some("codex")
    );
    assert_eq!(std::fs::read(&approvals_path).unwrap(), approvals_before);
    s.finish();
}
