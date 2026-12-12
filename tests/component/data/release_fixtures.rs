//! These are the documents used by the actual native and hosted entrypoints.
#[path = "../../artifact/support/fixture_config.rs"]
mod fixture_config;
use awman::data::config::file::{ConfigFile, FileKind};
#[test]
fn native_fixture_configs_load_through_the_production_resolver() {
    let s = crate::support::sandbox(
        "data::release_fixtures::native_fixture_configs_load_through_the_production_resolver",
    );
    for (fixture, scope, document) in fixture_config::all(s.root()) {
        let path = s.root().join(format!("{fixture}-{scope}.json"));
        std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let kind = if scope == "global" {
            FileKind::Global
        } else {
            FileKind::Repo
        };
        ConfigFile::load(&path, kind).unwrap_or_else(|e| panic!("{fixture} {scope}: {e}"));
    }
    let path = s.root().join("invalid-repo.json");
    std::fs::write(
        &path,
        r#"{"agents":{"auth":{"refresh":{"enabled":false}}}}"#,
    )
    .unwrap();
    let error = ConfigFile::load(&path, FileKind::Repo)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("may only be set in the global config file"),
        "{error}"
    );
    s.finish();
}
