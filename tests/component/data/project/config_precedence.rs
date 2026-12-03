use awman::data::{
    config::{
        ConfigFile, ConfigLayers, ConfigOverrides, EffectiveConfig, EnvSnapshot, FileKind,
        FlagConfig, Layer, ProjectLayer,
    },
    project::*,
};
use serde_json::json;
#[test]
fn project_layer_is_between_global_and_primary_and_never_effective_metadata() {
    let file = |value| ConfigFile::from_value(value, FileKind::Repo).unwrap();
    let project = ProjectLayer {
        file: file(json!({"agents":{"default":"project"}})),
        path: "/projects/api/config.json".into(),
        root: "/projects/api".into(),
        project_id: ProjectId::new(),
        revision: ProjectRevision::of_bytes(b"{}"),
        setup_source: SetupSource::PrimaryRepo,
    };
    let mut layers = ConfigLayers {
        global: file(json!({"agents":{"default":"global"}})),
        project: Some(project),
        repo: file(json!({"agents":{"default":"repo"}})),
        ..Default::default()
    };
    let resolve =
        |l| EffectiveConfig::resolve(l, FlagConfig::default(), EnvSnapshot::empty()).unwrap();
    assert_eq!(resolve(layers.clone()).agent().as_deref(), Some("repo"));
    layers.repo = ConfigFile::default();
    let c = resolve(layers.clone());
    assert_eq!(c.agent().as_deref(), Some("project"));
    assert_eq!(c.source_of("agents.default"), Layer::Project);
    assert!(c.value().get("project").is_none());
    layers.set = ConfigOverrides::parse_set_args(&["agents.default=override".into()]).unwrap();
    assert_eq!(resolve(layers).agent().as_deref(), Some("override"));
}

#[test]
fn work_item_leaves_inherit_primary_then_project_in_both_setup_modes() {
    use std::path::Path;
    for setup_source in [SetupSource::PrimaryRepo, SetupSource::Project] {
        let mut layers = ConfigLayers {
            global: ConfigFile::from_value(json!({"workItems":{"dir":"global-items","source":"local"}}), FileKind::Global).unwrap(),
            repo: ConfigFile::from_value(json!({"workItems":{"dir":"requests","source":"github","template":"templates/item.md","github":{"repository":"acme/repo"},"linear":{"teamId":"11111111-1111-4111-8111-111111111111"}}}), FileKind::Repo).unwrap(),
            project: Some(ProjectLayer {
                file: ConfigFile::default(), path: "/projects/shop/config.json".into(), root: "/projects/shop".into(),
                project_id: ProjectId::new(), revision: ProjectRevision::of_bytes(b"{}"), setup_source,
            }),
            ..Default::default()
        };
        let resolve = |layers| {
            EffectiveConfig::resolve(layers, FlagConfig::default(), EnvSnapshot::empty()).unwrap()
        };
        let primary = Path::new("/repos/api");
        let inherited = resolve(layers.clone());
        for key in [
            "workItems.dir",
            "workItems.source",
            "workItems.template",
            "workItems.github.repository",
            "workItems.linear.teamId",
        ] {
            assert_eq!(
                inherited.source_of(key),
                Layer::Repo,
                "{setup_source:?}: {key}"
            );
        }
        assert_eq!(
            inherited.work_items_template(primary),
            primary.join("templates/item.md")
        );
        layers.project.as_mut().unwrap().file = ConfigFile::from_value(json!({"workItems":{"dir":"chosen","source":"linear","template":"project-template.md","github":{"repository":"acme/project"}}}), FileKind::Repo).unwrap();
        let overridden = resolve(layers.clone());
        assert_eq!(overridden.work_items_dir(primary), primary.join("chosen"));
        assert_eq!(
            overridden.work_items_template(primary),
            primary.join("project-template.md")
        );
        assert_eq!(overridden.source_of("workItems.linear.teamId"), Layer::Repo);
        assert_eq!(
            overridden.source_of("workItems.github.repository"),
            Layer::Project
        );
        layers.set = ConfigOverrides::parse_set_args(&[
            "workItems.dir=run-items".into(),
            "workItems.github.repository=acme/run".into(),
        ])
        .unwrap();
        let run = resolve(layers);
        assert_eq!(run.work_items_dir(primary), primary.join("run-items"));
        assert_eq!(run.source_of("workItems.github.repository"), Layer::Set);
    }
}
