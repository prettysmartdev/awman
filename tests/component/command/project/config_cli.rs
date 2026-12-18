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
    for (scope, name, val) in [
        ("--global", "worktree.naming.prefix", "connor"),
        ("--project", "worktree.naming.prefixSeparator", "."),
        ("--project", "worktree.naming.partSeparator", "_"),
    ] {
        let mut args = vec!["config", "set", name, val, scope];
        if scope == "--project" {
            args.push("Payments");
        }
        let result = support::awman(&s).args(args).run();
        assert!(
            result.exit.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let get_naming = |key: &str| {
        let result = support::awman(&s)
            .args(["config", "get", key, "--project", "Payments", "--json"])
            .run();
        assert!(
            result.exit.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
    };
    assert_eq!(
        get_naming("worktree.naming.prefix")["source"],
        json!("global")
    );
    assert_eq!(
        get_naming("worktree.naming.prefixSeparator")["effective_value"],
        json!(".")
    );
    assert_eq!(
        get_naming("worktree.naming.partSeparator")["source"],
        json!("project")
    );
    let unset = support::awman(&s)
        .args([
            "config",
            "unset",
            "worktree.naming.partSeparator",
            "--project",
            "Payments",
        ])
        .run();
    assert!(
        unset.exit.success(),
        "{}",
        String::from_utf8_lossy(&unset.stderr)
    );
    assert_eq!(
        get_naming("worktree.naming.partSeparator")["effective_value"],
        json!("-")
    );
    assert_eq!(
        get_naming("worktree.naming.partSeparator")["source"],
        json!("default")
    );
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

#[test]
fn naming_repo_edits_inherit_and_unset_global_values() {
    use crate::support;
    use awman_test_support::fixtures::RepoBuilder;
    let s = support::sandbox(
        "command::project::config_cli::naming_repo_edits_inherit_and_unset_global_values",
    );
    let repo = RepoBuilder::new(&s, "api").file("README.md", "api").init();
    for args in [
        vec![
            "config",
            "set",
            "worktree.naming.prefix",
            "connor",
            "--global",
        ],
        vec![
            "config",
            "set",
            "worktree.naming.partSeparator",
            "_",
            "--repo",
        ],
        vec!["config", "set", "worktree.naming.prefix", "", "--repo"],
    ] {
        let result = support::awman(&s).current_dir(repo.path()).args(args).run();
        assert!(
            result.exit.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let get = |key: &str| {
        let result = support::awman(&s)
            .current_dir(repo.path())
            .args(["config", "get", key, "--json"])
            .run();
        assert!(
            result.exit.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
    };
    assert_eq!(get("worktree.naming.prefix")["effective_value"], json!(""));
    assert_eq!(get("worktree.naming.prefix")["source"], json!("repo"));
    let result = support::awman(&s)
        .current_dir(repo.path())
        .args(["config", "unset", "worktree.naming.prefix", "--repo"])
        .run();
    assert!(
        result.exit.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        get("worktree.naming.prefix")["effective_value"],
        json!("connor")
    );
    assert_eq!(get("worktree.naming.prefix")["source"], json!("global"));
    assert_eq!(
        get("worktree.naming.partSeparator")["effective_value"],
        json!("_")
    );
    s.finish();
}

#[test]
fn naming_project_resolution_uses_only_the_selected_setup_source_and_primary() {
    use crate::support;
    use awman::data::project::*;
    use awman_test_support::fixtures::RepoBuilder;

    let s = support::sandbox(
        "command::project::config_cli::naming_project_resolution_uses_only_the_selected_setup_source_and_primary",
    );
    let primary = RepoBuilder::new(&s, "primary")
        .file("README", "primary")
        .init();
    let sibling = RepoBuilder::new(&s, "sibling")
        .file("README", "sibling")
        .init();
    for (root, prefix) in [(primary.path(), "primary"), (sibling.path(), "sibling")] {
        let result = support::awman(&s)
            .current_dir(root)
            .args(["config", "set", "worktree.naming.prefix", prefix, "--repo"])
            .run();
        assert!(
            result.exit.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let env = support::env_snapshot(&s);
    let store = ProjectStore::from_env(&env).unwrap();
    let git = awman::engine::git::GitEngine::with_env(env.clone());
    let bindings: Vec<_> = [("primary", primary.path()), ("sibling", sibling.path())]
        .into_iter()
        .map(|(slug, root)| RepoBinding {
            id: RepoBindingId::new(),
            slug: RepoSlug::parse(slug).unwrap(),
            source: BindingSource::Local {
                root: root.canonicalize().unwrap(),
            },
            mount_scope: BindingMountScope::Directory,
        })
        .collect();
    for (name, setup, expected, source) in [
        ("Primary", SetupSource::PrimaryRepo, "primary", "repo"),
        ("Owned", SetupSource::Project, "project", "project"),
    ] {
        let record = store
            .create(NewProject {
                name: ProjectName::parse(name).unwrap(),
                repos: bindings.clone(),
                primary_repo_id: bindings[0].id,
                setup_source: setup,
                default_agent: None,
            })
            .unwrap();
        awman::command::project::ops::ProjectOperations::new(
            &store,
            &git,
            &env,
            awman::command::project::session::BindingAuthorizer::LocalOwner,
        )
        .approve(record.metadata.id, &record.revision)
        .unwrap();
        let set = support::awman(&s)
            .args([
                "config",
                "set",
                "worktree.naming.prefix",
                "project",
                "--project",
                name,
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
                "worktree.naming.prefix",
                "--project",
                name,
                "--json",
            ])
            .run();
        assert!(
            get.exit.success(),
            "{}",
            String::from_utf8_lossy(&get.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&get.stdout).unwrap();
        assert_eq!(value["effective_value"], json!(expected));
        assert_eq!(value["source"], json!(source));
        let record = store.find(record.metadata.id).unwrap();
        let entries =
            awman::command::commands::config::project_config_entries(&env, &record).unwrap();
        let entry = entries
            .iter()
            .find(|entry| entry.key == "worktree.naming.prefix")
            .unwrap();
        assert!(entry.settable);
        assert_eq!(entry.effective_value, Some(json!(expected)));
        assert_eq!(entry.provenance, source);
    }
    s.finish();
}
