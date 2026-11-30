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
