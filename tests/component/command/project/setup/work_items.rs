use super::*;
use awman::command::work_item::WorkItemResolver;

#[derive(Default)]
struct Sink;
impl UserMessageSink for Sink {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}

#[tokio::test]
async fn project_owned_local_item_resolves_by_number_local_prefix_and_path() {
    let w = World::new("command::project::setup::work_items::project_owned_local_item_resolves_by_number_local_prefix_and_path", SetupSource::Project);
    let path = w.project_dir().join("aspec/work-items/0042-project.md");
    w.store()
        .update_settings(w.record.metadata.id, &w.record.revision, &mut |doc| {
            doc["workItems"] = serde_json::json!({"dir": path.parent().unwrap()});
            Ok(())
        })
        .unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# Project item\n\nFrozen content").unwrap();
    let resolver = WorkItemResolver::new(w.session(), w.engines().git_engine);
    for reference in [
        "42".to_owned(),
        "local:42".to_owned(),
        path.display().to_string(),
    ] {
        let item = resolver
            .resolve(Some(&reference), &mut Sink)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(item.title, "Project item");
        assert_eq!(item.number, Some(42));
    }
}

// The helper's preliminary Default path is replaced by edit/spec.rs after
// admission. Test that production launch, where the guest path is consumed.
#[tokio::test]
async fn project_owned_edit_target_uses_project_guest_mount() {
    use awman::command::commands::{
        edit::{EditCommand, EditCommonFlags, EditSpecFlags, EditSubcommand},
        Command,
    };
    let s = support::sandbox(
        "command::project::setup::work_items::project_owned_edit_target_uses_project_guest_mount",
    );
    let mut f = super::super::launch_plan::fixture(&s, true, false);
    let directory = f.pin.setup_root.path().join("aspec/work-items");
    discovery::set_project_dir(&mut f, serde_json::json!(directory));
    let path = f
        .pin
        .setup_root
        .path()
        .join("aspec/work-items/0042-project.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "# Project item").unwrap();
    let (engines, runtime) = project_engines(&s, &mut f);
    let bus = EventBus::new(32);
    let front = ApiDispatchFrontend::new("edit spec", &[], bus.sender());
    let result = EditCommand::new(
        EditSubcommand::Spec(EditSpecFlags {
            common: EditCommonFlags {
                reference: "42".into(),
                headless: true,
                ..Default::default()
            },
        }),
        engines,
        f.session.clone(),
    )
    .run_with_frontend(Box::new(front))
    .await;
    let launches = runtime.launches.lock().unwrap();
    assert_eq!(launches.len(), 1, "{result:?}");
    assert!(launches[0]
        .prompt
        .as_ref()
        .unwrap()
        .contains("/awman/project/aspec/work-items/0042-project.md"));
    assert!(!f
        .pin
        .primary_binding()
        .host_root
        .join("aspec/work-items/0042-project.md")
        .exists());
}

fn project_engines(
    s: &TestSandbox,
    f: &mut super::super::launch_plan::Fixture,
) -> (Engines, Arc<Recorder>) {
    f.session
        .add_overrides(awman::data::config::ConfigOverrides::new(vec![
            (
                "agents.auth.refresh.enabled".into(),
                serde_json::json!(false),
            ),
            ("agents.default".into(), serde_json::json!("codex")),
        ]))
        .unwrap();
    f.session
        .set_lease_images(awman::data::worker::lease_images::LeaseImageBinding {
            project: format!("sha256:{}", "b".repeat(64)),
            agents: [("codex".into(), format!("sha256:{}", "a".repeat(64)))].into(),
        });
    let runtime = Arc::new(Recorder::new_for_tests(true, false));
    let auth = AuthPathResolver::at_home(s.home());
    let overlay = Arc::new(OverlayEngine::with_auth_resolver(auth.clone()));
    let engines = Engines {
        runtime: runtime.clone(),
        container_runtime: Some(awman::engine::container::ContainerRuntime::docker_handle(
            f.env.clone(),
        )),
        sandbox_runtime: None,
        git_engine: Arc::new(GitEngine::with_env(f.env.clone())),
        overlay_engine: overlay.clone(),
        auth_engine: Arc::new(AuthEngine::with_paths(
            auth,
            awman::data::fs::ApiPaths::from_env(&f.env).unwrap(),
        )),
        agent_engine: Arc::new(AgentEngine::new(overlay, runtime.clone())),
        workflow_state_store: Arc::new(WorkflowStateStore::new(&f.session)),
        credential_monitor: None,
        global_config: Arc::new(
            awman::data::config::effective::process_binding::ProcessBinding::from_config(
                &f.session.effective_config(),
            )
            .unwrap()
            .snapshot(&f.session.effective_config()),
        ),
        ephemeral_secrets: Arc::new(Default::default()),
        lease_workflow_review: None,
    };
    (engines, runtime)
}

mod discovery;

#[tokio::test]
async fn project_owned_creation_allocates_in_project_directory_and_uses_its_mount() {
    use awman::command::commands::{
        new::{NewCommand, NewInput, NewSpecFlags, NewSubcommand},
        Command,
    };
    let s=support::sandbox("command::project::setup::work_items::project_owned_creation_allocates_in_project_directory_and_uses_its_mount");
    let mut f = super::super::launch_plan::fixture(&s, true, false);
    let project = f.pin.setup_root.path().to_path_buf();
    discovery::set_project_dir(&mut f, serde_json::json!(project.join("aspec/work-items")));
    std::fs::create_dir_all(project.join("aspec/work-items")).unwrap();
    std::fs::write(
        project.join("aspec/work-items/0042-existing.md"),
        "# Existing",
    )
    .unwrap();
    std::fs::write(
        project.join("aspec/work-items/0000-template.md"),
        "# {{title}}\n\n{{summary}}\nNumber: {{number}}\n",
    )
    .unwrap();
    let primary = f.pin.primary_binding().host_root.join("aspec/work-items");
    std::fs::create_dir_all(&primary).unwrap();
    std::fs::write(primary.join("0900-unrelated.md"), "# unrelated").unwrap();
    let (engines, rt) = project_engines(&s, &mut f);
    let bus = EventBus::new(32);
    let command = NewCommand::new(
        NewSubcommand::Spec(NewSpecFlags {
            input: NewInput {
                title: Some("Next item".into()),
                summary: Some("A summary".into()),
            },
            ..Default::default()
        }),
        awman::command::project::authoring::AuthoringModes {
            non_interactive: true,
            ..Default::default()
        },
        engines,
        f.session.clone(),
    );
    let result = command
        .run_with_frontend(Box::new(ApiDispatchFrontend::new(
            "new spec",
            &[],
            bus.sender(),
        )))
        .await;
    let launches = rt.launches.lock().unwrap();
    assert_eq!(launches.len(), 1, "{result:?}");
    assert!(launches[0]
        .prompt
        .as_ref()
        .unwrap()
        .contains("/awman/project/aspec/work-items/0043-next-item.md"));
    assert!(!primary.join("0043-next-item.md").exists());
    // The recording runtime refuses launch: the unused project seed is removed.
    assert!(!project.join("aspec/work-items/0043-next-item.md").exists());
}
