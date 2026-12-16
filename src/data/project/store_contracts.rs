// Persisted store/config/session journeys belong to the component tier.
use super::tests::{authorize, draft, env};
use super::*;
use crate::data::config::effective::ProjectConfigSource;
use crate::data::config::{
    ConfigLayers, ConfigOverrides, EffectiveConfig, EnvSnapshot, FlagConfig, Layer,
};
use awman_test_support::{TestCase, TestSandbox};
use serde_json::json;

fn sandbox(id: &'static str) -> TestSandbox {
    super::testing::sandbox(TestCase::component(id))
}

#[test]
fn round_trip_revisions_approval_and_individual_corruption() {
    let s = sandbox("project::round_trip_revisions_approval_and_individual_corruption");
    let env = env(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    assert!(store.discover().projects.is_empty());
    assert!(!store.projects_dir().exists(), "discovery must not write");
    assert!(store
        .create_with_setup(draft(&s, "Cancelled"), &mut |root| {
            std::fs::write(root.join("Dockerfile.dev"), "FROM scratch").unwrap();
            Err(crate::data::error::DataError::Other("cancelled".into()))
        })
        .is_err());
    assert!(store.discover().projects.is_empty());
    let r = store.create(draft(&s, "支払い")).unwrap();
    assert_eq!(r.status, ProjectStatus::NeedsApproval);
    assert!(r.config_path.starts_with(s.awman_home()));
    assert_eq!(store.load(&r.dir_name).unwrap().metadata, r.metadata);
    assert!(store.create(draft(&s, "支払い")).is_err());
    let r = authorize(&store, &r);
    assert_eq!(r.status, ProjectStatus::Ready);
    let next = store
        .update_settings(r.metadata.id, &r.revision, &mut |doc| {
            doc["agents"] = json!({"default":"codex"});
            Ok(())
        })
        .unwrap();
    assert_eq!(next.status, ProjectStatus::Ready);
    assert_eq!(next.metadata, r.metadata);
    assert!(matches!(
        store.update_settings(r.metadata.id, &r.revision, &mut |_| Ok(())),
        Err(ProjectStoreError::RevisionConflict { .. })
    ));
    assert!(store
        .update_settings(next.metadata.id, &next.revision, &mut |doc| {
            doc["project"]["setupSource"] = json!("primaryRepo");
            Ok(())
        })
        .is_err());
    let renamed = store
        .update_metadata(next.metadata.id, &next.revision, &mut |m| {
            m.name = ProjectName::parse("Renamed")?;
            Ok(())
        })
        .unwrap();
    assert_eq!(renamed.dir_name, next.dir_name);
    assert_eq!(renamed.metadata.id, next.metadata.id);
    assert_eq!(renamed.metadata.setup_source, SetupSource::Project);
    assert_eq!(renamed.status, ProjectStatus::NeedsApproval);
    assert!(store
        .update_metadata(renamed.metadata.id, &renamed.revision, &mut |_| Ok(()))
        .is_err());
    let valid = store.create(draft(&s, "Other")).unwrap();
    let corrupt = store.projects_dir().join("broken");
    std::fs::create_dir(&corrupt).unwrap();
    std::fs::write(corrupt.join("config.json"), "{oops").unwrap();
    let discovery = store.discover();
    assert_eq!(discovery.projects.len(), 2);
    assert_eq!(discovery.malformed.len(), 1);
    assert!(store.find(valid.metadata.id).is_ok());
    let duplicate = store.projects_dir().join("duplicate");
    std::fs::create_dir(&duplicate).unwrap();
    std::fs::write(
        duplicate.join("config.json"),
        std::fs::read(&valid.config_path).unwrap(),
    )
    .unwrap();
    let discovery = store.discover();
    assert_eq!(discovery.projects.len(), 1);
    assert_eq!(discovery.malformed.len(), 3);
    assert!(matches!(
        store.find(valid.metadata.id),
        Err(ProjectStoreError::DuplicateId(_))
    ));
    assert!(store.load(&valid.dir_name).is_err());
    assert_eq!(
        std::fs::read_to_string(corrupt.join("config.json")).unwrap(),
        "{oops"
    );
    s.finish();
}

#[test]
fn project_owned_config_excludes_repo_but_retains_all_policies_and_env_names() {
    let s = sandbox(
        "project::project_owned_config_excludes_repo_but_retains_all_policies_and_env_names",
    );
    let env = env(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let r = store.create(draft(&s, "Payments")).unwrap();
    let r = store
        .update_settings(r.metadata.id, &r.revision, &mut |doc| {
            doc["agents"] = json!({"default":"project","flags":{"my-agent":["p"]}});
            doc["runtime"] = json!({"builtin":{"network":{"mode":"none"}}});
            Ok(())
        })
        .unwrap();
    let root = match &r.metadata.repos[0].source {
        BindingSource::Local { root } => root.clone(),
        _ => unreachable!(),
    };
    std::fs::create_dir(root.join(".awman")).unwrap();
    std::fs::write(
        root.join(".awman/config.json"),
        r#"{"agents":{"default":"repo"},"workItems":{"dir":"requests"},"workflows":{"prerequisites":{"ssh":{"use":"deny"}}}}"#,
    )
    .unwrap();
    let env = EnvSnapshot::with_overrides([
        ("HOME", s.home().to_string_lossy().to_string()),
        ("AWMAN_HOME", s.awman_home().to_string_lossy().to_string()),
        ("AWMAN_AGENTS_FLAGS_MY_AGENT", "env".into()),
    ]);
    let source = ProjectConfigSource {
        record: &r,
        repos: vec![(
            r.metadata.repos[0].id,
            r.metadata.repos[0].slug.clone(),
            root.clone(),
        )],
    };
    let layers = ConfigLayers::load_with_project(
        &env,
        Some(&root),
        Some(&source),
        ConfigOverrides::default(),
    )
    .unwrap();
    assert_eq!(layers.repo.agents, None);
    assert_eq!(layers.repo.workflows, None);
    assert_eq!(
        layers.repo.work_items.as_ref().unwrap().dir.as_deref(),
        Some("requests")
    );
    assert!(layers
        .map_names("agents.flags")
        .contains(&"my-agent".to_string()));
    let config = EffectiveConfig::resolve(layers, FlagConfig::default(), env).unwrap();
    assert_eq!(config.agent().as_deref(), Some("project"));
    assert_eq!(config.work_items_dir(&root), root.join("requests"));
    assert_eq!(config.source_of("agents.default"), Layer::Project);
    assert_eq!(
        config.value().pointer("/agents/flags/my-agent"),
        Some(&json!(["env"]))
    );
    assert_eq!(config.dockerfile_path(&root), r.dir.join("Dockerfile.dev"));
    assert_eq!(config.setup_source(), Some(SetupSource::Project));
    assert_eq!(config.project_revision(), Some(&r.revision));
    assert_eq!(
        config.prerequisite_policy(Default::default()).ssh.use_,
        crate::data::config::workflows::CredentialUse::Deny
    );
    assert_ne!(
        config
            .trusted_prerequisite_policy(Default::default())
            .ssh
            .use_,
        crate::data::config::workflows::CredentialUse::Deny
    );
    s.finish();
}

#[test]
fn invocation_reload_keeps_frozen_config_and_project_worktrees() {
    use crate::data::session::{Session, SessionOpenOptions};
    let s = sandbox("project::invocation_reload_keeps_frozen_config_and_project_worktrees");
    let env = env(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let r = store.create(draft(&s, "Payments")).unwrap();
    let r = store
        .update_settings(r.metadata.id, &r.revision, &mut |doc| {
            doc["agents"] = json!({"default":"codex"});
            Ok(())
        })
        .unwrap();
    let r = authorize(&store, &r);
    let b = &r.metadata.repos[0];
    let root = match &b.source {
        BindingSource::Local { root } => root.clone(),
        _ => unreachable!(),
    };
    let pin = ProjectPin {
        project_id: r.metadata.id,
        name: r.metadata.name.clone(),
        dir_name: r.dir_name.clone(),
        config_revision: r.revision.clone(),
        metadata_digest: r.metadata.digest(),
        setup_source: r.metadata.setup_source,
        setup_root: SetupRoot::Project {
            root: r.dir.clone(),
            project_id: r.metadata.id,
            dir_name: r.dir_name.clone(),
        },
        bindings: vec![PinnedBinding {
            id: b.id,
            slug: b.slug.clone(),
            mount_scope: b.mount_scope,
            host_root: root.clone(),
            authority: crate::data::mount_authority::MountAuthority::local_invocation(&root),
            is_git: false,
        }],
        primary: b.id,
        subdir: None,
    };
    assert_eq!(
        ProjectPin::from_persisted(&pin.to_persisted()).unwrap(),
        pin
    );
    let mut session = Session::open_at_directory_root(
        root.clone(),
        SessionOpenOptions {
            env: Some(env),
            project: Some(pin.membership()),
            ..Default::default()
        },
    )
    .unwrap();
    session.pin_project(pin, &r).unwrap();
    assert_eq!(session.definition_root(), r.dir);
    assert_eq!(session.effective_config().agent().as_deref(), Some("codex"));
    let newer = store
        .update_settings(r.metadata.id, &r.revision, &mut |doc| {
            doc["agents"]["default"] = json!("claude");
            Ok(())
        })
        .unwrap();
    session.reload_config().unwrap();
    assert_eq!(
        session.effective_config().agent().as_deref(),
        Some("claude")
    );
    session.freeze_project_config().unwrap();
    store
        .update_settings(newer.metadata.id, &newer.revision, &mut |doc| {
            doc["agents"]["default"] = json!("other");
            Ok(())
        })
        .unwrap();
    session.reload_config().unwrap();
    assert_eq!(
        session.effective_config().agent().as_deref(),
        Some("claude")
    );
    let wt = s.work().join("checkout");
    std::fs::create_dir(&wt).unwrap();
    let checkout = Session::open_worktree_with_invoker_config(wt.clone(), wt, &session).unwrap();
    assert_eq!(checkout.project_key(), session.project_key());
    assert_eq!(checkout.setup_root(), session.setup_root());
    assert_eq!(
        checkout.effective_config().agent().as_deref(),
        Some("claude")
    );
    s.finish();
}

/// Security review M10: an agent that rewrites its own project's name or UUID
/// to another project's cannot make that approved project unlaunchable; the
/// unapproved copy is the one isolated as malformed.
#[test]
fn colliding_names_and_ids_resolve_in_favour_of_the_approved_record() {
    let s = sandbox("project::colliding_names_and_ids_resolve_in_favour_of_the_approved_record");
    let env = env(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let billing = authorize(&store, &store.create(draft(&s, "Billing")).unwrap());
    let search = authorize(&store, &store.create(draft(&s, "Search")).unwrap());
    let rewrite = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&search.config_path).unwrap()).unwrap();
        edit(&mut doc);
        std::fs::write(&search.config_path, serde_json::to_vec(&doc).unwrap()).unwrap();
    };

    // The agent in "Search" takes "Billing"'s name.
    rewrite(&|doc| doc["project"]["name"] = json!("billing"));
    let discovery = store.discover();
    assert_eq!(discovery.projects.len(), 1);
    assert_eq!(discovery.projects[0].metadata.id, billing.metadata.id);
    assert!(discovery
        .malformed
        .iter()
        .any(|m| m.dir_name == search.dir_name.as_str()
            && matches!(m.error, ProjectStoreError::NameConflict(_))));
    assert_eq!(
        store.find(billing.metadata.id).unwrap().dir_name,
        billing.dir_name
    );
    assert_eq!(
        store.find_by_name("Billing").unwrap().dir_name,
        billing.dir_name
    );

    // ... or its UUID.
    rewrite(&|doc| {
        doc["project"]["name"] = json!("Search");
        doc["project"]["id"] = json!(billing.metadata.id.to_string());
    });
    let found = store.find(billing.metadata.id).unwrap();
    assert_eq!(found.dir_name, billing.dir_name);
    assert_eq!(found.status, ProjectStatus::Ready);
    assert!(store
        .discover()
        .malformed
        .iter()
        .any(|m| m.dir_name == search.dir_name.as_str()));

    // Two unapproved colliders stay ambiguous.
    let pending = store.create(draft(&s, "Pending")).unwrap();
    let copy = store.projects_dir().join("pending-copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::write(
        copy.join("config.json"),
        std::fs::read(&pending.config_path).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        store.find(pending.metadata.id),
        Err(ProjectStoreError::DuplicateId(_))
    ));
}

// Approval baselines cross the persisted project and private authority stores.
#[test]
fn approval_records_the_canonical_metadata_bytes_with_the_digest() {
    let s = sandbox("data::project::approval_baseline_recorded");
    let e = env(&s);
    let store = ProjectStore::from_env(&e).unwrap();
    let created = store.create(draft(&s, "Shop")).unwrap();
    let approved = authorize(&store, &created);
    let approvals = ProjectApprovalStore::from_env(&e).unwrap();
    let baseline = approvals
        .approved_baseline(approved.metadata.id)
        .unwrap()
        .expect("an approved project has a baseline");
    match &baseline {
        ApprovedBaseline::Recorded { metadata, digest } => {
            assert_eq!(**metadata, approved.metadata);
            assert_eq!(digest, &approved.metadata.digest());
            assert_eq!(
                crate::data::fs::hash::sha256_hex(metadata.canonical_bytes()),
                *digest
            );
        }
        other => panic!("expected a recorded baseline, got {other:?}"),
    }
    assert_eq!(
        approvals
            .approved_digest(approved.metadata.id)
            .unwrap()
            .as_deref(),
        Some(baseline.digest())
    );
    assert_eq!(approvals.approved_baseline(ProjectId::new()).unwrap(), None);
}

#[test]
fn a_digest_only_approval_is_legacy_and_preserves_project_readiness() {
    let s = sandbox("data::project::approval_baseline_legacy");
    let e = env(&s);
    let store = ProjectStore::from_env(&e).unwrap();
    let created = store.create(draft(&s, "Shop")).unwrap();
    let approved = authorize(&store, &created);
    let id = approved.metadata.id;
    let approvals = ProjectApprovalStore::from_env(&e).unwrap();
    let path = crate::data::fs::data_paths::data_home(&e)
        .unwrap()
        .join("project-approvals.json");
    let read =
        || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap() };

    // A record written before the baseline contract has no `baseline` field.
    let mut legacy = read();
    legacy["records"][id.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("baseline")
        .expect("new approvals carry a baseline");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(
        approvals.approved_baseline(id).unwrap(),
        Some(ApprovedBaseline::LegacyDigestOnly {
            digest: approved.metadata.digest()
        })
    );
    // The legacy digest still approves the unchanged project.
    assert_eq!(store.find(id).unwrap().status, ProjectStatus::Ready);
}

#[test]
fn a_mismatched_approval_baseline_is_refused_without_rewriting_the_store() {
    let s = sandbox("data::project::approval_baseline_mismatched");
    let e = env(&s);
    let store = ProjectStore::from_env(&e).unwrap();
    let created = store.create(draft(&s, "Shop")).unwrap();
    let approved = authorize(&store, &created);
    let id = approved.metadata.id;
    let approvals = ProjectApprovalStore::from_env(&e).unwrap();
    let path = crate::data::fs::data_paths::data_home(&e)
        .unwrap()
        .join("project-approvals.json");
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    legacy["records"][id.to_string()]
        .as_object_mut()
        .unwrap()
        .remove("baseline")
        .expect("new approvals carry a baseline");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(
        approvals.approved_baseline(id).unwrap(),
        Some(ApprovedBaseline::LegacyDigestOnly {
            digest: approved.metadata.digest()
        })
    );

    // A legacy record gaining tampered baseline bytes must still fail closed.
    legacy["records"][id.to_string()]["baseline"] = json!("{\"name\":\"other\"}");
    let tampered = serde_json::to_vec(&legacy).unwrap();
    std::fs::write(&path, &tampered).unwrap();
    assert!(approvals.approved_baseline(id).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        tampered,
        "a refused baseline read must not rewrite the authority store"
    );
}
