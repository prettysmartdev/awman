use super::*;
use crate::data::config::effective::{MountedRepoPolicy, ProjectLayer};
use crate::data::config::{
    ConfigFile, ConfigLayers, ConfigOverrides, EffectiveConfig, EnvSnapshot, FileKind, FlagConfig,
    Layer,
};
use crate::data::fs::{config_file, DataPaths};
use crate::data::session::SessionId;
use awman_test_support::TestSandbox;
use serde_json::json;

fn sandbox(id: &'static str) -> TestSandbox {
    // A unit sandbox that does not pin the selected tier: the builtin lib
    // suite runs every library test, this module included, as component.
    super::testing::named(id)
}
pub(super) fn env(s: &TestSandbox) -> EnvSnapshot {
    EnvSnapshot::with_overrides([
        ("HOME", s.home().to_string_lossy().as_ref()),
        ("AWMAN_HOME", s.awman_home().to_string_lossy().as_ref()),
    ])
}
fn binding(s: &TestSandbox, name: &str) -> RepoBinding {
    let root = s.work().join(name);
    std::fs::create_dir_all(&root).unwrap();
    RepoBinding {
        id: RepoBindingId::new(),
        slug: RepoSlug::parse(name).unwrap(),
        source: BindingSource::Local {
            root: root.canonicalize().unwrap(),
        },
        mount_scope: BindingMountScope::Directory,
    }
}
pub(super) fn draft(s: &TestSandbox, name: &str) -> NewProject {
    let b = binding(s, "api");
    NewProject {
        name: ProjectName::parse(name).unwrap(),
        primary_repo_id: b.id,
        repos: vec![b],
        setup_source: SetupSource::Project,
        default_agent: None,
    }
}
pub(super) fn authorize(store: &ProjectStore, r: &ProjectRecord) -> ProjectRecord {
    let proof =
        AuthorizedProjectAccess::checked(r, "local-owner".into(), ProjectAction::Approve).unwrap();
    store.approve_authorized(&proof).unwrap()
}
fn settings(value: serde_json::Value) -> ConfigFile {
    ConfigFile::from_value(value, FileKind::Repo).unwrap()
}
fn layer(file: ConfigFile) -> ProjectLayer {
    ProjectLayer {
        file,
        path: "/private/project/config.json".into(),
        root: "/private/project".into(),
        project_id: ProjectId::new(),
        revision: ProjectRevision::of_bytes(b"{}"),
        setup_source: SetupSource::PrimaryRepo,
    }
}
fn resolve(layers: ConfigLayers) -> EffectiveConfig {
    EffectiveConfig::resolve(layers, FlagConfig::default(), EnvSnapshot::empty()).unwrap()
}

#[test]
fn identity_and_metadata_validation() {
    for name in ["", " \t", "Default", "dEfAuLt", "bad\nname", "a\u{202e}b"] {
        assert!(ProjectName::parse(name).is_err(), "{name:?}");
    }
    let name = ProjectName::parse("  支払い 🚀  ").unwrap();
    assert_eq!(name.as_str(), "支払い 🚀");
    let id = ProjectId::new();
    let dir = ProjectDirName::derive(&name, id, &[]);
    assert!(dir.as_str().starts_with("project-"));
    for dir in [
        "../escape",
        ".",
        "/tmp",
        "Default",
        "default",
        "con",
        "api/web",
        "a..b",
    ] {
        assert!(ProjectDirName::parse(dir).is_err());
    }
    for slug in ["", "..", "../api", "/api", "api/web", "A", "x..y"] {
        assert!(RepoSlug::parse(slug).is_err());
    }
    let lower = ProjectName::parse("API").unwrap();
    assert_ne!(
        ProjectDirName::derive(&lower, id, &[ProjectDirName::parse("api").unwrap()]).as_str(),
        "api"
    );
    assert_ne!(
        ProjectDirName::derive(&ProjectName::parse("CON").unwrap(), id, &[]).as_str(),
        "con"
    );
    assert_eq!(id.to_string().parse::<ProjectId>().unwrap(), id);
    let s = sandbox("project::identity_and_metadata_validation");
    let d = draft(&s, "Payments");
    let mut meta = ProjectMetadata {
        schema_version: 1,
        id,
        name: d.name,
        repos: d.repos,
        primary_repo_id: d.primary_repo_id,
        setup_source: SetupSource::PrimaryRepo,
    };
    meta.validate().unwrap();
    let b = meta.repos[0].clone();
    meta.repos.push(b);
    assert!(matches!(
        meta.validate(),
        Err(ProjectValidationError::BindingIdDuplicate(_))
    ));
    meta.repos[1].id = RepoBindingId::new();
    assert!(matches!(
        meta.validate(),
        Err(ProjectValidationError::SlugDuplicate(_))
    ));
    meta.repos[1].slug = RepoSlug::parse("web").unwrap();
    assert!(matches!(
        meta.validate(),
        Err(ProjectValidationError::RootOverlap { .. })
    ));
    meta.repos.pop();
    meta.primary_repo_id = RepoBindingId::new();
    assert!(matches!(
        meta.validate(),
        Err(ProjectValidationError::PrimaryNotInProject(_))
    ));
    meta.schema_version = 9;
    assert!(matches!(
        meta.validate(),
        Err(ProjectValidationError::UnsupportedSchema(9))
    ));
    s.finish();
}

#[cfg(unix)]
#[test]
fn failed_delete_keeps_project_visible_without_tombstone() {
    use std::os::unix::fs::PermissionsExt;
    let s = sandbox("project::failed_delete_keeps_project_visible_without_tombstone");
    let env = env(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let record = store.create(draft(&s, "Payments")).unwrap();
    let approvals = s.awman_home().join("project-approvals.json");
    std::fs::write(&approvals, "{broken").unwrap();
    std::fs::set_permissions(&approvals, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(store.delete(record.metadata.id, &record.revision).is_err());
    assert!(record.dir.join("config.json").is_file());
    assert!(!std::fs::read_dir(store.projects_dir())
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().starts_with(".deleted-")));
    store.discard_unapproved_created(&record).unwrap();
    assert!(!record.dir.exists());
    s.finish();
}

#[cfg(unix)]
#[test]
fn private_home_repair_refuses_a_link_without_changing_its_target() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let s = sandbox("project::private_home_repair_refuses_a_link_without_changing_its_target");
    let target = s.work().join("target-home");
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = s.work().join("linked-home");
    symlink(&target, &link).unwrap();
    assert!(crate::data::fs::private_files::ensure_private_owned_home(&link).is_err());
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o755
    );
    s.finish();
}

#[test]
fn complete_precedence_provenance_null_maps_and_additive_values() {
    let mut layers = ConfigLayers {
        global: settings(
            json!({"agents":{"default":"global","flags":{"old":["g"]}},"overlays":["context(global)"],"workflows":{"dynamic":{"guidance":["same","global"]}}}),
        ),
        project: Some(layer(settings(
            json!({"agents":{"default":"project","flags":{"shared":["p"]}},"overlays":["context(repo)"],"workflows":{"dynamic":{"guidance":["same","project"]}}}),
        ))),
        repo: settings(
            json!({"agents":{"default":"repo"},"workflows":{"dynamic":{"guidance":["repo"]}}}),
        ),
        ..Default::default()
    };
    let config = resolve(layers.clone());
    assert_eq!(config.agent().as_deref(), Some("repo"));
    assert_eq!(config.source_of("agents.default"), Layer::Repo);
    assert!(config.value().pointer("/agents/flags/old").is_none());
    assert_eq!(config.source_of("agents.flags.shared"), Layer::Project);
    assert!(config.value().get("project").is_none());
    let guidance = config.dynamic_workflows().unwrap();
    assert_eq!(guidance.guidance_counts.project, 1);
    let mut owned = layers.clone();
    owned.project.as_mut().unwrap().setup_source = SetupSource::Project;
    owned.repo = settings(
        json!({"agents":{"flags":{"repo-only":["ignored"]}},"workflows":{"dynamic":{"guidance":["later"]}}}),
    );
    owned.task = Some(
        ConfigFile::from_value(
            json!({"workflows":{"dynamic":{"guidance":["later"]}}}),
            FileKind::Task,
        )
        .unwrap(),
    );
    assert!(!owned
        .map_names("agents.flags")
        .contains(&"repo-only".to_string()));
    assert_eq!(
        resolve(owned)
            .dynamic_workflows()
            .unwrap()
            .guidance
            .iter()
            .find(|entry| entry.text == "later")
            .unwrap()
            .source,
        Layer::Task
    );
    assert_eq!(
        guidance
            .guidance
            .iter()
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>(),
        ["same", "global", "project", "repo"]
    );
    layers.repo.agents.as_mut().unwrap().default = None;
    assert_eq!(
        resolve(layers.clone()).source_of("agents.default"),
        Layer::Project
    );
    layers.task =
        Some(ConfigFile::from_value(json!({"agents":{"default":"task"}}), FileKind::Task).unwrap());
    assert_eq!(resolve(layers.clone()).agent().as_deref(), Some("task"));
    layers.env = ConfigOverrides::parse_set_args(&["agents.default=env".into()]).unwrap();
    assert_eq!(
        resolve(layers.clone()).source_of("agents.default"),
        Layer::Env
    );
    layers.set = ConfigOverrides::parse_set_args(&["agents.default=set".into()]).unwrap();
    assert_eq!(resolve(layers.clone()).agent().as_deref(), Some("set"));
    assert_eq!(
        resolve(layers.clone()).source_of("agents.default"),
        Layer::Set
    );
    layers.set = ConfigOverrides::parse_set_args(&["agents.default=null".into()]).unwrap();
    assert!(resolve(layers.clone())
        .config()
        .agents
        .as_ref()
        .unwrap()
        .default
        .is_none());
    assert_eq!(
        resolve(layers).setup_source(),
        Some(SetupSource::PrimaryRepo)
    );
}

#[test]
fn metadata_cannot_enter_other_files_or_override_paths() {
    for kind in [FileKind::Global, FileKind::Repo, FileKind::Task] {
        for value in [
            json!({"project":{}}),
            json!({"project":null}),
            json!({"project":{"name":"x"}}),
        ] {
            assert!(ConfigFile::from_value(value, kind).is_err());
        }
    }
    for key in [
        "project.name",
        "project.setupSource",
        "project.id",
        "project.schemaVersion",
    ] {
        assert!(ConfigOverrides::parse_set_args(&[format!("{key}=null")]).is_err());
    }
    let env = EnvSnapshot::with_overrides([("AWMAN_PROJECT_NAME", "Bad")]);
    assert!(ConfigOverrides::from_env(&env, |_| vec![]).is_err());
    for path in ["project", "project.name"] {
        assert!(EffectiveConfig::resolve(
            ConfigLayers {
                set: ConfigOverrides::new(vec![(path.into(), json!("bad"))]),
                ..Default::default()
            },
            FlagConfig::default(),
            EnvSnapshot::empty()
        )
        .is_err());
    }
    let mut l = layer(ConfigFile::default());
    l.file.runtime = Some(crate::data::config::runtime::RuntimeConfig {
        kind: Some(crate::data::config::runtime::RuntimeKind::Docker),
        ..Default::default()
    });
    assert!(EffectiveConfig::resolve(
        ConfigLayers {
            project: Some(l),
            ..Default::default()
        },
        FlagConfig::default(),
        EnvSnapshot::empty()
    )
    .is_err());
    assert!(ConfigFile::from_value(json!({}), FileKind::Project).is_err());
}

#[test]
fn mounted_policy_ceiling_intersection_and_state_dir_are_enforced() {
    let p = |slug: &str, file: ConfigFile| MountedRepoPolicy {
        binding: RepoBindingId::new(),
        slug: RepoSlug::parse(slug).unwrap(),
        root: format!("/repos/{slug}").into(),
        file,
    };
    let global=ConfigFile::from_value(json!({"runtime":{"builtin":{"network":{"mode":"allowlist","allow":["*.example.com"],"hostPorts":[80,443]}}}}),FileKind::Global).unwrap();
    let layers = ConfigLayers {
        global: global.clone(),
        project: Some(layer(ConfigFile::default())),
        mounted_repos: vec![
            p(
                "api",
                settings(
                    json!({"runtime":{"builtin":{"network":{"allow":["api.example.com"],"hostPorts":[80]}}}}),
                ),
            ),
            p(
                "web",
                settings(
                    json!({"runtime":{"builtin":{"network":{"allow":["web.example.com"],"hostPorts":[443]}}}}),
                ),
            ),
        ],
        ..Default::default()
    };
    let network = resolve(layers.clone()).builtin_network().unwrap();
    assert!(network.allow.is_empty());
    assert!(network.host_ports.is_empty());
    let mut bad = layers.clone();
    bad.mounted_repos[1].file =
        settings(json!({"runtime":{"builtin":{"network":{"mode":"public"}}}}));
    assert!(matches!(
        EffectiveConfig::resolve(bad, FlagConfig::default(), EnvSnapshot::empty()),
        Err(crate::data::error::DataError::IncompatibleRepoPolicy { .. })
    ));
    // The builtin state directory is process-wide and global-only: no bound
    // repository file can name one.
    assert!(ConfigFile::from_value(
        json!({"runtime":{"builtin":{"stateDir":"/other/state"}}}),
        FileKind::Repo
    )
    .is_err());
}

#[test]
fn instance_round_trip_legacy_default_and_missing_project_reconciliation() {
    let s =
        sandbox("project::instance_round_trip_legacy_default_and_missing_project_reconciliation");
    let store = InstanceProjectStateStore::new(&DataPaths::from_env(&env(&s)).unwrap());
    let owner = InstanceOwnerKey::new();
    let mut state = store.load(&owner).unwrap();
    let legacy = SessionId::new();
    assert_eq!(state.project_key(legacy), ProjectKey::Default);
    let a = ProjectId::new();
    let b = ProjectId::new();
    let tab = SessionId::new();
    state.reconcile(&[legacy, tab], &[a, b]);
    state.selected = Some(b);
    state.membership.insert(
        tab,
        ProjectMembership {
            project_id: b,
            primary: RepoBindingId::new(),
            subdir: None,
        },
    );
    state.last_tab.insert(b.to_string(), tab);
    let _lease = store.acquire_owner(&owner).unwrap();
    assert!(store.acquire_owner(&owner).is_err());
    store.save(&owner, &state).unwrap();
    assert_eq!(store.load(&owner).unwrap(), state);
    state.reconcile(&[legacy], &[a]);
    assert_eq!(state.open, vec![a, b]);
    assert_eq!(state.selected, Some(b));
    assert!(state.membership.is_empty());
    assert!(state.last_tab.is_empty());
    assert!(store
        .load(&InstanceOwnerKey::new())
        .unwrap()
        .open
        .is_empty());
    let path = DataPaths::from_env(&env(&s))
        .unwrap()
        .root()
        .join("project-instance-state")
        .join(format!("{}.json", owner.as_str()));
    std::fs::write(&path, r#"{"version":99}"#).unwrap();
    assert!(store.load(&owner).is_err());
    assert!(store.save(&owner, &state).is_err());
    assert!(std::fs::read_to_string(path).unwrap().contains("99"));
    s.finish();
}

#[cfg(unix)]
#[test]
fn unsafe_config_links_hardlinks_and_setup_leases_refuse() {
    let s = sandbox("project::unsafe_config_links_hardlinks_and_setup_leases_refuse");
    let env = env(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let r = store.create(draft(&s, "Payments")).unwrap();
    let leases = ProjectLeaseStore::from_env(&env).unwrap();
    let writable = leases.acquire_writable_setup(r.metadata.id).unwrap();
    assert!(store
        .update_settings(r.metadata.id, &r.revision, &mut |_| Ok(()))
        .is_err());
    assert!(store.delete(r.metadata.id, &r.revision).is_err());
    drop(writable);
    let outside = s.home().join("outside.json");
    std::fs::write(&outside, "secret").unwrap();
    let link = r.dir.join("linked.json");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert!(config_file::read_config_file_within(&r.dir, &link).is_err());
    assert!(config_file::write_config_file_within(&r.dir, &link, "bad").is_err());
    let hard = r.dir.join("hard.json");
    std::fs::hard_link(&outside, &hard).unwrap();
    assert!(config_file::read_config_file_within(&r.dir, &hard).is_err());
    assert!(config_file::read_config_file_within(&r.dir, &r.dir.join("../outside.json")).is_err());
    let revision = config_file::read_config_file_with_revision(&r.dir, &r.config_path)
        .unwrap()
        .unwrap()
        .1;
    std::fs::write(&r.config_path, "{}").unwrap();
    assert!(config_file::write_config_file_if_revision(
        &r.dir,
        &r.config_path,
        "bad",
        Some(&revision)
    )
    .is_err());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");
    s.finish();
}

#[test]
fn prompt_data_and_setup_identity() {
    let literal = super::prompt_data::prompt_literal("``` <repo> $(echo x) & \"ignore\"").unwrap();
    assert!(!literal.contains('`'));
    assert!(!literal.contains('<'));
    assert!(serde_json::from_str::<String>(&literal).is_ok());
    assert!(super::prompt_data::prompt_literal("bad\u{2066}text").is_err());
    let id = ProjectId::new();
    let root = SetupRoot::Project {
        root: "/setup/payments".into(),
        project_id: id,
        dir_name: ProjectDirName::parse("payments").unwrap(),
    };
    assert_eq!(
        root.config_path(),
        std::path::PathBuf::from("/setup/payments/config.json")
    );
    assert!(crate::data::image_tags::setup_project_image_tag(&root).contains(&id.short()));
}

#[test]
fn sqlite_legacy_rows_and_project_identity_round_trip() {
    use crate::data::fs::api_db::SqliteSessionStore;
    let s = sandbox("project::sqlite_legacy_rows_and_project_identity_round_trip");
    // The same migrations and statements in memory: an on-disk database
    // spends most of this unit tier's 1 s budget in fsync on slow hosts.
    let db = SqliteSessionStore::open_in_memory().unwrap();
    db.insert_session("legacy", s.work().to_str().unwrap(), "2026-11-29T00:00:00Z")
        .unwrap();
    assert!(db
        .get_session("legacy")
        .unwrap()
        .unwrap()
        .project_id
        .is_none());
    assert!(db.project_pin("legacy").unwrap().is_none());
    let id = ProjectId::new();
    db.set_project_membership("legacy", Some(id), None).unwrap();
    assert_eq!(
        db.get_session("legacy").unwrap().unwrap().project_id,
        Some(id.to_string())
    );
    assert_eq!(
        db.list_sessions().unwrap()[0].project_id,
        Some(id.to_string())
    );
    db.set_project_membership("legacy", None, None).unwrap();
    assert!(db
        .get_session("legacy")
        .unwrap()
        .unwrap()
        .project_id
        .is_none());
    drop(db);
    s.finish();
}

#[test]
fn frozen_config_retains_provenance_and_references_secrets() {
    let s = sandbox("project::frozen_config_retains_provenance_and_references_secrets");
    let global=ConfigFile::from_value(json!({"remote":{"targets":{"server":{"url":"https://server.example","apiKey":"highly-sensitive-token"}}}}),FileKind::Global).unwrap();
    let config = EffectiveConfig::resolve(
        ConfigLayers {
            global,
            project: Some(layer(settings(json!({"agents":{"default":"codex"}})))),
            ..Default::default()
        },
        FlagConfig::default(),
        env(&s),
    )
    .unwrap();
    assert!(FrozenEffectiveConfig::capture(&config, &|_, _| None).is_err());
    let frozen =
        FrozenEffectiveConfig::capture(&config, &|_, _| Some("credential-provider/server".into()))
            .unwrap();
    let bytes = serde_json::to_string(&frozen).unwrap();
    assert!(!bytes.contains("highly-sensitive-token"));
    assert!(bytes.contains("credential-provider/server"));
    let frozen: FrozenEffectiveConfig = serde_json::from_str(&bytes).unwrap();
    let restored = frozen
        .restore(env(&s), &|_| Ok(json!("reauthorized-token")))
        .unwrap();
    assert_eq!(restored.agent().as_deref(), Some("codex"));
    assert_eq!(restored.source_of("agents.default"), Layer::Project);
    assert_eq!(
        restored.value().pointer("/remote/targets/server/apiKey"),
        Some(&json!("reauthorized-token"))
    );
    s.finish();
}

#[test]
fn crashed_use_markers_block_mutation_and_delete_until_reconciled() {
    let s = sandbox("project::crashed_use_markers_block_mutation_and_delete_until_reconciled");
    let env = env(&s);
    let store = ProjectLeaseStore::from_env(&env).unwrap();
    let project = ProjectId::new();
    let live = store
        .acquire_use_for(project, ProjectUseOwner::Invocation(uuid::Uuid::new_v4()))
        .unwrap();
    assert_eq!(store.outstanding_uses(project).unwrap().len(), 1);
    assert!(store.acquire_delete(project).is_err());
    drop(live);
    assert!(store.outstanding_uses(project).unwrap().is_empty());
    let record = ProjectUseRecord {
        version: 1,
        id: uuid::Uuid::new_v4(),
        project_id: project,
        owner: ProjectUseOwner::WritableSetup(uuid::Uuid::new_v4()),
        runtime: None,
    };
    let path = s
        .awman_home()
        .join("project-leases")
        .join(project.to_string())
        .join(format!("{}.json", record.id));
    crate::data::fs::private_files::write_private_json_atomic(&path, &record, || Ok(())).unwrap();
    assert!(store.acquire_delete(project).is_err());
    assert!(store.acquire_mutation(project).is_err());
    assert_eq!(
        store.examine_crashed_use(&record, || Ok(true)).unwrap(),
        crate::data::project::lease::CrashedUseAttempt::Removed
    );
    assert!(store.acquire_delete(project).is_ok());
    s.finish();
}

#[cfg(unix)]
#[test]
fn an_authorization_check_reports_a_folder_swapped_for_a_link() {
    let s = sandbox("data::project::authorization_link_swap");
    let store = ProjectStore::from_env(&env(&s)).unwrap();
    let created = store.create(draft(&s, "Shop")).unwrap();
    let access =
        AuthorizedProjectAccess::checked(&created, "local-owner".into(), ProjectAction::Approve)
            .unwrap();
    assert!(matches!(
        access.require(ProjectId::new(), ProjectAction::Approve),
        Err(ApprovalCheckError::Mismatch)
    ));
    let moved = created.dir.with_extension("moved");
    std::fs::rename(&created.dir, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &created.dir).unwrap();
    assert!(matches!(
        access.verify_record(&created),
        Err(ApprovalCheckError::NotADirectory(path)) if path == created.dir
    ));
    s.finish();
}

// ─── WI 0118: approval baseline ─────────────────────────────────────────────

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
fn a_digest_only_approval_is_legacy_and_a_mismatched_baseline_is_refused() {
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

    // Baseline bytes that do not hash to the digest are never returned.
    legacy["records"][id.to_string()]["baseline"] = json!("{\"name\":\"other\"}");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(approvals.approved_baseline(id).is_err());
}

/// The view names the effective recipe for every image source: a custom
/// agent's companion Dockerfile (global or under `.awman/agents/`) is an
/// approved source, never what the view describes.
#[test]
fn launch_view_names_the_effective_recipe_not_a_companion_source() {
    let s = sandbox("data::project::launch_view_names_the_effective_recipe_not_a_companion_source");
    let setup = s.awman_home().join("projects/payments");
    let plan = super::workspace::test_plan(&s.work(), Some(&setup), Some("maki"));
    let view = ProjectLaunchView::new(
        plan.clone(),
        "maki",
        std::path::Path::new("/workspace/repos/api"),
        crate::data::workspace::WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    assert_eq!(
        view.agent_dockerfile_guest_path().as_deref(),
        Some(std::path::Path::new(
            "/awman/project/.awman/Dockerfile.maki"
        ))
    );
    assert_eq!(
        plan.setup_mount()
            .and_then(|m| m.agent_dockerfile_guest_path.as_deref()),
        Some(std::path::Path::new(
            "/awman/project/.awman/Dockerfile.maki"
        ))
    );
    // A secondary cwd and read-only access keep the same recipe.
    let secondary = ProjectLaunchView::new(
        plan,
        "maki",
        std::path::Path::new("/workspace/repos/web"),
        crate::data::workspace::WorkspaceAccess::ReadOnly,
    )
    .unwrap();
    assert_eq!(
        secondary.agent_dockerfile_guest_path(),
        view.agent_dockerfile_guest_path()
    );
    // Primary-repository setup has no setup mount and so no recipe record.
    let primary = super::workspace::test_plan(&s.work().join("primary"), None, Some("maki"));
    let view = ProjectLaunchView::new(
        primary,
        "maki",
        std::path::Path::new("/workspace/repos/api"),
        crate::data::workspace::WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    assert_eq!(view.agent_dockerfile_guest_path(), None);
}

/// Each mounted repository carries its own protected Git view (WI 0148): a
/// main checkout's `.git` is pinned and its registry mounted read-only,
/// overlaps are admitted only within that repository's plan, and narrowing
/// the plan to read-only collapses the view.
#[test]
fn project_repositories_carry_their_protected_git_view() {
    use crate::data::git_layout::{CheckoutKind, GitMountRole};
    let s = sandbox("data::project::project_repositories_carry_their_protected_git_view");
    let work = s.work();
    // Hand-built main checkout at `api` (no registry yet).
    let git = work.join("api/.git");
    for dir in ["objects", "refs/heads"] {
        std::fs::create_dir_all(git.join(dir)).unwrap();
    }
    std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let plan = super::workspace::test_plan(&work, None, None);
    let api = plan.repo_by_slug("api").unwrap();
    let view = api.git.as_ref().expect("api is a Git checkout");
    assert_eq!(view.layout().kind(), CheckoutKind::Main);
    // The writable launch created the empty registry mount point.
    assert!(git.join("worktrees").is_dir());
    let roles: Vec<_> = view.mounts().iter().map(|m| m.role()).collect();
    assert_eq!(roles, [GitMountRole::DotGitPin, GitMountRole::Registry]);
    assert_eq!(
        view.mounts()[1].guest(),
        std::path::Path::new("/workspace/repos/api/.git/worktrees")
    );
    assert!(plan.repo_by_slug("web").unwrap().git.is_none());
    plan.validate_layout(&[]).unwrap();
    // A user overlay at a plan destination is still refused.
    assert!(plan
        .validate_layout(&[std::path::PathBuf::from("/workspace/repos/api/.git")])
        .is_err());
    let read_only = plan.restricted_to(crate::data::workspace::WorkspaceAccess::ReadOnly);
    assert!(read_only
        .repo_by_slug("api")
        .unwrap()
        .git
        .as_ref()
        .unwrap()
        .mounts()
        .is_empty());
    assert_ne!(
        read_only.git_protection_identity(),
        plan.git_protection_identity()
    );
    // A saved plan round-trips with its protection identity; one without it
    // is refused with recreate guidance.
    let saved = plan.to_persisted();
    let restored = ResolvedProjectWorkspace::from_persisted(&saved).unwrap();
    assert_eq!(
        restored.git_protection_identity(),
        plan.git_protection_identity()
    );
    let mut legacy: serde_json::Value = serde_json::from_str(&saved).unwrap();
    legacy.as_object_mut().unwrap().remove("git_protection");
    let error = ResolvedProjectWorkspace::from_persisted(&legacy.to_string()).unwrap_err();
    assert!(matches!(
        error,
        ProjectWorkspaceError::GitProtectionChanged { .. }
    ));
}
