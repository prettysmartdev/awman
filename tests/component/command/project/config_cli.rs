use awman::{
    command::commands::config::{collect_config_rows, ConfigDocs},
    data::config::Layer,
};
use serde_json::json;
#[test]
fn config_projection_identifies_project_origin_and_hides_metadata() {
    let global = json!({"agents":{"default":"global"}});
    let project = json!({"agents":{"default":"project"}});
    let repo = json!({});
    let effective = project.clone();
    let source = |_: &str| Layer::Project;
    let rows = collect_config_rows(&ConfigDocs {
        global: &global,
        project: Some(&project),
        repo: &repo,
        effective: &effective,
        source: &source,
    });
    let row = rows.iter().find(|r| r.field == "agents.default").unwrap();
    assert_eq!(row.project_value.as_deref(), Some("project"));
    assert!(row.project_writable);
    assert_eq!(row.source, Layer::Project);
    assert!(!rows.iter().any(|r| r.field.starts_with("project.")));
    assert_eq!(
        serde_json::to_value(row).unwrap()["project"],
        json!("project")
    );
}

#[test]
fn project_cli_get_show_and_set_use_the_root_project_config() {
    use crate::support;
    use awman::data::project::*;
    let s = support::sandbox(
        "command::project::config_cli::project_cli_get_show_and_set_use_the_root_project_config",
    );
    let store = ProjectStore::from_env(&support::env_snapshot(&s)).unwrap();
    let root = s.work().join("api");
    std::fs::create_dir(&root).unwrap();
    let b = RepoBinding {
        id: RepoBindingId::new(),
        slug: RepoSlug::parse("api").unwrap(),
        source: BindingSource::Local {
            root: root.canonicalize().unwrap(),
        },
        mount_scope: BindingMountScope::Directory,
    };
    let r = store
        .create(NewProject {
            name: ProjectName::parse("Payments").unwrap(),
            repos: vec![b.clone()],
            primary_repo_id: b.id,
            setup_source: SetupSource::Project,
            default_agent: None,
        })
        .unwrap();
    // Security review M5: unapproved metadata is never used to read bound
    // repositories' configuration.
    let unapproved = support::awman(&s)
        .args(["config", "show", "--project", "Payments", "--json"])
        .run();
    assert!(!unapproved.exit.success());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&unapproved.stdout),
        String::from_utf8_lossy(&unapproved.stderr)
    );
    assert!(said.contains("needs metadata approval"), "{said}");
    let env = support::env_snapshot(&s);
    let git = awman::engine::git::GitEngine::with_env(env.clone());
    let r = awman::command::project::ops::ProjectOperations::new(
        &store,
        &git,
        &env,
        awman::command::project::session::BindingAuthorizer::LocalOwner,
    )
    .approve(r.metadata.id, &r.revision)
    .unwrap()
    .record;
    let set = support::awman(&s)
        .args([
            "config",
            "set",
            "agents.default",
            "codex",
            "--project",
            "Payments",
        ])
        .run();
    assert!(
        set.exit.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let get = support::awman(&s)
        .args([
            "config",
            "get",
            "agents.default",
            "--project",
            "Payments",
            "--json",
        ])
        .run();
    assert!(
        get.exit.success(),
        "{}",
        String::from_utf8_lossy(&get.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&get.stdout).unwrap();
    assert_eq!(value["effective_value"], json!("codex"));
    assert_eq!(value["source"], json!("project"));
    assert_eq!(value["setupSource"], json!("project"));
    let show = support::awman(&s)
        .args(["config", "show", "--project", "Payments", "--json"])
        .run();
    assert!(
        show.exit.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["setupSource"], json!("project"));
    assert!(!r.dir.join(".awman/config.json").exists());
    let rejected = support::awman(&s)
        .args([
            "config",
            "set",
            "project.name",
            "Forged",
            "--project",
            "Payments",
        ])
        .run();
    assert!(!rejected.exit.success());
    assert_eq!(
        store.find(r.metadata.id).unwrap().metadata.name.as_str(),
        "Payments"
    );
    s.finish();
}
