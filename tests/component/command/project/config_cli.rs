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

#[test]
fn collection_projection_keeps_scope_local_positions_and_masks_edit_sources() {
    use awman::data::config::{fields, show::ConfigRowKind};
    let global = json!({"workflows":{"dynamic":{"guidance":["shared", "global, second", "global third"]}}, "overlays":["env(A,B)"], "remote":{"targets":{"server":{"url":"https://target.invalid", "apiKey":"a-secret"}}}});
    let project = json!({"workflows":{"dynamic":{"guidance":["project only"]}}});
    let repo = json!({"workflows":{"dynamic":{"guidance":["repo first", "shared"]}}});
    let effective = json!({"workflows":{"dynamic":{"guidance":["shared", "global, second", "global third", "project only", "repo first"]}}});
    let rows = collect_config_rows(&ConfigDocs {
        global: &global,
        project: Some(&project),
        repo: &repo,
        effective: &effective,
        source: &|_| Layer::Repo,
    });
    for key in ["agents.flags", "workflows.dynamic.agentsToModels"] {
        let row = rows.iter().find(|r| r.field == key).unwrap();
        assert!(matches!(row.shape, ConfigRowKind::MapHeader { .. }));
        assert!(row.meta.capabilities.add_member);
        assert!(!row.meta.capabilities.set);
    }
    let parent = rows
        .iter()
        .find(|r| r.field == "workflows.dynamic.guidance")
        .unwrap();
    assert!(matches!(parent.shape, ConfigRowKind::ListHeader { .. }));
    assert_eq!(
        parent.typed.global,
        Some(json!(["shared", "global, second", "global third"]))
    );
    let entry = rows
        .iter()
        .find(|r| r.field == "workflows.dynamic.guidance.1")
        .unwrap();
    assert_eq!(entry.meta.list_index, Some(1));
    assert_eq!(entry.typed.global, Some(json!("global, second")));
    assert_eq!(entry.typed.repo, Some(json!("shared")));
    assert_eq!(entry.typed.project, None);
    assert_eq!(entry.typed.effective, None);
    assert!(entry.effective_value.is_none());
    assert!(
        fields::resolve(&entry.field).is_err(),
        "positional identity must not become an edit target"
    );
    let secret = rows
        .iter()
        .find(|r| r.field == "remote.targets.server.apiKey")
        .unwrap();
    assert!(secret.sensitive);
    assert_eq!(secret.global_value.as_deref(), Some("••••"));
    assert_eq!(secret.typed, Default::default());
    assert!(!serde_json::to_string(secret).unwrap().contains("a-secret"));
    for key in [
        "runtime.builtin.images",
        "runtime.builtin.registries",
        "tui.integrations",
    ] {
        let row = rows.iter().find(|r| r.field == key).unwrap();
        assert!(matches!(row.shape, ConfigRowKind::ObjectHeader));
        assert!(!row.meta.capabilities.any());
    }
}

#[tokio::test]
async fn structured_dialog_writes_only_the_selected_scope_and_echoes_rejected_input() {
    use awman::command::commands::config::{
        ConfigCommand, ConfigCommandFrontend, ConfigEditRejection, ConfigEditRequest,
        ConfigFieldRow, ConfigShowFlags, ConfigSubcommand,
    };
    use awman::command::commands::Command;
    use awman::command::error::CommandError;
    use awman::data::config::{config_json::config_field_json, show::ConfigListEdit};
    use awman::data::message::{UserMessage, UserMessageSink};
    use awman::data::session::{Session, SessionOpenOptions};
    use awman_test_support::fixtures::{ConfigTree, RepoBuilder};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    type Presented = Vec<(Vec<ConfigFieldRow>, Option<ConfigEditRejection>)>;
    struct Dialog {
        edits: VecDeque<ConfigEditRequest>,
        seen: Arc<Mutex<Presented>>,
    }
    impl UserMessageSink for Dialog {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    impl ConfigCommandFrontend for Dialog {
        fn present_config_table(
            &mut self,
            rows: &[ConfigFieldRow],
            rejected: Option<&ConfigEditRejection>,
        ) -> Result<Option<ConfigEditRequest>, CommandError> {
            self.seen
                .lock()
                .unwrap()
                .push((rows.to_vec(), rejected.cloned()));
            Ok(self.edits.pop_front())
        }
    }
    let s = crate::support::sandbox("command::project::config_cli::structured_dialog_writes_only_the_selected_scope_and_echoes_rejected_input");
    let repo = RepoBuilder::new(&s, "repo").init();
    let initial_repo = json!(["repo first", "shared", "repo third"]);
    ConfigTree::new()
        .global(json!({"tui":{"backend":"builtin"}, "workflows":{"dynamic":{"guidance":["shared", "global, only"]}}}))
        .repo(json!({"workflows":{"dynamic":{"guidance":initial_repo}}}))
        .write(&s, Some(repo.path()));
    let env = crate::support::env_snapshot(&s);
    let global = awman::data::config::file::global_config_path(&env).unwrap();
    let global_before = std::fs::read(&global).unwrap();
    let session = Session::open_at_git_root(
        repo.path().to_path_buf(),
        repo.path().to_path_buf(),
        SessionOpenOptions {
            env: Some(env),
            ..Default::default()
        },
    )
    .unwrap();
    let field = "workflows.dynamic.guidance";
    let invalid = ConfigListEdit::append(Some(&initial_repo), "   ").unwrap();
    let valid = ConfigListEdit::append(
        Some(&initial_repo),
        "commas, quotes \"λ\", backslash\\\nnext line",
    )
    .unwrap();
    let seen = Arc::new(Mutex::new(vec![]));
    let edits = VecDeque::from([
        ConfigEditRequest::list(field, invalid.clone(), false),
        ConfigEditRequest::list(field, valid.clone(), false),
        ConfigEditRequest::list(
            field,
            ConfigListEdit::remove(Some(&valid.to_value()), 1).unwrap(),
            false,
        ),
        ConfigEditRequest::list(field, ConfigListEdit::whole(vec![]), false),
        ConfigEditRequest::unset(field, false),
        ConfigEditRequest::list(
            "agents.flags.42",
            ConfigListEdit::whole(vec!["--arg=a,b".into(), "two words".into()]),
            false,
        ),
        ConfigEditRequest::list(
            "agents.yolo.disallowedTools",
            ConfigListEdit::whole(vec!["one,two".into(), "three words".into()]),
            false,
        ),
        // Review round 1: display text is never comma-split into the list.
        ConfigEditRequest::to_field(field, "split, me", false),
    ]);
    ConfigCommand::new(
        ConfigSubcommand::Show(ConfigShowFlags { json: false }),
        session,
    )
    .run_with_frontend(Box::new(Dialog {
        edits,
        seen: seen.clone(),
    }))
    .await
    .unwrap();
    let snapshots = seen.lock().unwrap();
    assert_eq!(snapshots.len(), 9);
    let raw = snapshots[8].1.as_ref().expect("raw list text is refused");
    assert_eq!(
        raw.edit,
        awman::data::config::show::ConfigEditValue::Raw("split, me".into())
    );
    let rejection = snapshots[1].1.as_ref().unwrap();
    assert_eq!(
        rejection.edit,
        awman::data::config::show::ConfigEditValue::List(invalid)
    );
    assert!(
        snapshots[1]
            .0
            .iter()
            .find(|r| r.field == field)
            .unwrap()
            .typed
            .repo
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap()
            .len()
            == 3
    );
    let parent = |i: usize| snapshots[i].0.iter().find(|r| r.field == field).unwrap();
    assert_eq!(parent(2).typed.repo, Some(valid.to_value()));
    assert_eq!(
        parent(3).typed.repo.as_ref().unwrap()[1],
        json!("repo third")
    );
    assert_eq!(parent(4).typed.repo, Some(json!([])));
    assert_eq!(
        parent(4).typed.effective,
        Some(json!(["shared", "global, only"]))
    );
    assert_eq!(parent(5).typed.repo, None);
    assert_eq!(std::fs::read(&global).unwrap(), global_before);
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(repo.path().join(".awman/config.json")).unwrap())
            .unwrap();
    assert_eq!(config_field_json(&saved, field), None);
    assert_eq!(
        config_field_json(&saved, "agents.flags.42"),
        Some(&json!(["--arg=a,b", "two words"]))
    );
    assert_eq!(
        config_field_json(&saved, "agents.yolo.disallowedTools"),
        Some(&json!(["one,two", "three words"]))
    );
    let object = snapshots[0]
        .0
        .iter()
        .find(|r| r.field == "runtime.builtin.images")
        .unwrap();
    assert_eq!(
        object.meta.file_target.as_ref().unwrap().path,
        repo.path()
            .join(".awman")
            .join("config.json")
            .display()
            .to_string()
    );
    assert!(object
        .meta
        .help
        .as_ref()
        .unwrap()
        .contains(&global.display().to_string()));
}

#[test]
fn project_cli_config_set_retains_its_existing_comma_list_encoding() {
    use super::journeys::World;
    use awman::data::config::config_json::config_field_json;
    use awman::data::project::SetupSource;
    let w = World::new("command::project::config_cli::project_cli_config_set_retains_its_existing_comma_list_encoding");
    let record = w.create("Shop", SetupSource::Project);
    let result = crate::support::awman(&w.s)
        .args([
            "project",
            "edit",
            "Shop",
            "--config-set",
            "workflows.dynamic.guidance=first, second",
            "--config-set",
            "overlays=one,two",
            "--json",
        ])
        .run();
    assert!(
        result.exit.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let doc = w.record(record.metadata.id).settings.to_value();
    assert_eq!(
        config_field_json(&doc, "workflows.dynamic.guidance"),
        Some(&json!(["first", "second"]))
    );
    assert_eq!(
        config_field_json(&doc, "overlays"),
        Some(&json!(["one", "two"]))
    );
}

/// Review round 1: `config set` keeps working when spelling variants already
/// coexist in different layers; a write that introduces one is refused.
#[test]
fn config_set_checks_only_names_the_write_introduces() {
    use crate::support;
    use awman_test_support::fixtures::RepoBuilder;
    let s = support::sandbox(
        "command::project::config_cli::config_set_checks_only_names_the_write_introduces",
    );
    let repo = RepoBuilder::new(&s, "api")
        .file(
            ".awman/config.json",
            json!({"agents":{"flags":{"my_agent":["--repo"]}}}).to_string(),
        )
        .init();
    let run = |args: &[&str]| {
        support::awman(&s)
            .current_dir(repo.path())
            .args(args.iter().copied())
            .run()
    };
    let seeded = run(&["config", "set", "agents.flags.my-agent", "x", "--global"]);
    assert!(
        !seeded.exit.success(),
        "a new global spelling variant of a repo name is refused"
    );
    // Seed the variant directly, as a hand-edited file would.
    let global = awman::data::config::file::global_config_path(&support::env_snapshot(&s)).unwrap();
    let mut doc: serde_json::Value = std::fs::read(&global)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}));
    doc["agents"]["flags"] = json!({"my-agent": ["--global"]});
    std::fs::create_dir_all(global.parent().unwrap()).unwrap();
    std::fs::write(&global, doc.to_string()).unwrap();
    for args in [
        [
            "config",
            "set",
            "worktree.naming.prefix",
            "connor",
            "--global",
        ],
        ["config", "set", "worktree.naming.prefix", "repo", "--repo"],
    ] {
        let result = run(&args);
        assert!(
            result.exit.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    s.finish();
}
