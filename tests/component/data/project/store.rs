use crate::support;
use awman::data::{config::EnvSnapshot, project::*};
#[test]
fn project_catalogue_conflicts_do_not_damage_other_records() {
    let s = support::sandbox(
        "data::project::store::project_catalogue_conflicts_do_not_damage_other_records",
    );
    let env =
        EnvSnapshot::with_overrides([("AWMAN_HOME", s.awman_home().to_string_lossy().to_string())]);
    let store = ProjectStore::from_env(&env).unwrap();
    let root = s.work().join("api");
    std::fs::create_dir_all(&root).unwrap();
    let binding = RepoBinding {
        id: RepoBindingId::new(),
        slug: RepoSlug::parse("api").unwrap(),
        source: BindingSource::Local {
            root: root.canonicalize().unwrap(),
        },
        mount_scope: BindingMountScope::Directory,
    };
    let record = store
        .create(NewProject {
            name: ProjectName::parse("Payments").unwrap(),
            primary_repo_id: binding.id,
            repos: vec![binding],
            setup_source: SetupSource::PrimaryRepo,
            default_agent: None,
        })
        .unwrap();
    let updated = store
        .update_settings(record.metadata.id, &record.revision, &mut |doc| {
            doc["agents"] = serde_json::json!({"default":"codex"});
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        store.update_settings(record.metadata.id, &record.revision, &mut |_| Ok(())),
        Err(ProjectStoreError::RevisionConflict { .. })
    ));
    assert_eq!(
        store.find(record.metadata.id).unwrap().revision,
        updated.revision
    );
    let broken = store.projects_dir().join("broken");
    std::fs::create_dir(&broken).unwrap();
    std::fs::write(broken.join("config.json"), "oops").unwrap();
    let discovered = store.discover();
    assert_eq!(discovered.projects.len(), 1);
    assert_eq!(discovered.malformed.len(), 1);
    assert_eq!(
        store.find(record.metadata.id).unwrap().metadata,
        record.metadata
    );
    s.finish();
}
