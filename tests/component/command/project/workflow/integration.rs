//! Production command journeys spanning resolution, mount views and resume.
use super::super::{
    chat_exec,
    launch_plan::{fixture, Fixture},
};
use super::mount_subsets::flags;
use awman::{
    command::{
        commands::{
            api_server::event_bus::EventBus,
            exec_workflow::{ExecWorkflowCommand, ExecWorkflowCommandFlags},
            Command,
        },
        error::CommandError,
    },
    data::{
        workflow_state::WorkflowState,
        workflow_state_store::{project_state_root, WorkflowStateStore},
    },
    frontend::api::command_frontend::ApiDispatchFrontend,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const WORKFLOW: &str = "title = 'integration'\n[[step]]\nname = 'selected'\nprompt = 'read {{work_item_content}}'\nrepo = 'web'\nrepos = ['web']\n";
fn write(root: &Path, relative: &str, body: &str) -> PathBuf {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    path
}
fn project(s: &awman_test_support::TestSandbox) -> Fixture {
    let mut f = fixture(s, true, false);
    f.session
        .add_overrides(awman::data::config::ConfigOverrides::new(vec![(
            "agents.auth.refresh.enabled".into(),
            serde_json::json!(false),
        )]))
        .unwrap();
    f.session
        .set_lease_images(awman::data::worker::lease_images::LeaseImageBinding {
            project: format!("sha256:{}", "b".repeat(64)),
            agents: [("codex".into(), format!("sha256:{}", "a".repeat(64)))].into(),
        });
    f
}
async fn run(
    s: &awman_test_support::TestSandbox,
    f: &Fixture,
    flags: ExecWorkflowCommandFlags,
) -> (
    Result<awman::command::commands::exec_workflow::ExecWorkflowOutcome, CommandError>,
    String,
    Arc<chat_exec::Runtime>,
) {
    let runtime = Arc::new(chat_exec::Runtime::new());
    let engines = chat_exec::engines(s, &f.session, runtime.clone());
    let bus = EventBus::new(4096);
    let mut log = bus.subscribe_log();
    let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    let result = ExecWorkflowCommand::new(flags, engines, f.session.clone())
        .run_with_frontend(Box::new(frontend))
        .await;
    let mut output = String::new();
    while let Ok(event) = log.try_recv() {
        output.push_str(&serde_json::to_string(&event).unwrap());
        output.push('\n');
    }
    (result, output, runtime)
}
fn store(f: &Fixture) -> WorkflowStateStore {
    WorkflowStateStore::at_git_root(
        project_state_root(&f.env, &f.pin, f.session.working_dir()).unwrap(),
    )
}
fn saved(f: &Fixture, key: Option<&str>) -> WorkflowState {
    store(f).load_for_key(key, "integration").unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_lookup_reports_collisions_and_missing_locations() {
    let s = crate::support::sandbox("command::project::workflow::integration::workflow_lookup_reports_collisions_and_missing_locations");
    let f = project(&s);
    let relative = Path::new(".awman/workflows/integration.toml");
    write(
        f.pin.setup_root.path(),
        relative.to_str().unwrap(),
        WORKFLOW,
    );
    let (_, output, runtime) = run(&s, &f, flags(relative, false)).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    let (_, output, runtime) = run(&s, &f, flags(Path::new("integration.toml"), false)).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    // Colliding files require prerequisite selection; ./ is an exact cwd path.
    write(
        f.session.working_dir(),
        relative.to_str().unwrap(),
        "invalid workflow",
    );
    let (result, _, runtime) = run(&s, &f, flags(relative, false)).await;
    assert!(matches!(
        result.unwrap_err(),
        CommandError::AmbiguousWorkflowFile { .. }
    ));
    assert!(runtime.launches.lock().unwrap().is_empty());
    let (result, output, runtime) = run(
        &s,
        &f,
        flags(Path::new("./.awman/workflows/integration.toml"), false),
    )
    .await;
    // An unparsable file keeps its typed error; the report names the stage.
    assert!(matches!(result.unwrap_err(), CommandError::Data(_)));
    assert!(output.contains("loading workflow"), "{output}");
    assert!(runtime.launches.lock().unwrap().is_empty());
    let missing = Path::new("missing-workflow.toml");
    let (result, output, runtime) = run(&s, &f, flags(missing, false)).await;
    assert!(result.is_err());
    assert!(
        output.contains(
            serde_json::to_string(&f.session.working_dir().join(missing).display().to_string())
                .unwrap()
                .trim_matches('"')
        ),
        "{output}"
    );
    assert!(
        output.contains(
            serde_json::to_string(&f.pin.setup_root.path().join(missing).display().to_string())
                .unwrap()
                .trim_matches('"')
        ),
        "{output}"
    );
    assert!(runtime.launches.lock().unwrap().is_empty());
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn scoped_local_snapshot_reaches_a_step_that_omits_its_repository_and_is_saved_for_resume() {
    let s = crate::support::sandbox("command::project::workflow::integration::scoped_local_snapshot_reaches_a_step_that_omits_its_repository_and_is_saved_for_resume");
    let f = project(&s);
    write(
        &f.pin.bindings[0].host_root,
        "aspec/work-items/0042-api.md",
        "# Frozen API item\n",
    );
    write(
        &f.pin.bindings[1].host_root,
        "aspec/work-items/0042-web.md",
        "# Other item\n",
    );
    let path = write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        WORKFLOW,
    );
    let mut options = flags(&path, false);
    options.work_item = Some("repo:api:42".into());
    let (_, output, runtime) = run(&s, &f, options.clone()).await;
    {
        let launches = runtime.launches.lock().unwrap();
        let launch = launches.first().unwrap_or_else(|| panic!("{output}"));
        assert!(launch
            .overlays
            .iter()
            .any(|m| m.container_path.starts_with("/awman/work-items")
                && !m.host_path.starts_with(&f.pin.bindings[0].host_root)));
        assert!(!launch
            .overlays
            .iter()
            .any(|m| m.container_path.starts_with("/workspace/repos/api")));
    }
    let state_dir = store(&f).dir();
    let states: Vec<_> = std::fs::read_dir(state_dir)
        .unwrap()
        .map(|e| {
            WorkflowStateStore::read_state_path(&e.unwrap().path())
                .unwrap()
                .unwrap()
        })
        .collect();
    let state = &states[0];
    assert_eq!(state.work_item_key.as_deref(), Some("0042"));
    assert_eq!(
        state.work_item_source_id.as_deref(),
        Some("local:aspec/work-items/0042-api.md")
    );
    assert_eq!(
        state.work_item_snapshot.as_ref().unwrap().content,
        "# Frozen API item\n"
    );
    assert!(state.project_run.is_some());
    let scopes = &state.project_run.as_ref().unwrap().repository_scopes;
    assert_eq!(scopes["step:selected"].cwd, f.pin.bindings[1].id);
    assert_eq!(scopes["step:selected"].mounted, vec![f.pin.bindings[1].id]);
    let (_, output, resumed) = run(&s, &f, options).await;
    assert_eq!(resumed.launches.lock().unwrap().len(), 1, "{output}");
    assert!(
        output.contains("local:aspec/work-items/0042-api.md"),
        "{output}"
    );
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn unattended_resume_refuses_setup_context_image_checkout_and_selection_drift() {
    let s = crate::support::sandbox("command::project::workflow::integration::unattended_resume_refuses_setup_context_image_checkout_and_selection_drift");
    let f = project(&s);
    let path = write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        WORKFLOW,
    );
    let options = flags(&path, false);
    let (_, output, runtime) = run(&s, &f, options.clone()).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    let original = saved(&f, None);
    for (kind, expected) in [
        ("setup", "setup file"),
        ("context", "repository context"),
        ("image", "image"),
        ("checkout", "checkout map"),
        ("selection", "mount selection"),
        ("saved selection", "mount selection"),
    ] {
        let mut previous = original.clone();
        let identity = previous.project_run.as_mut().unwrap();
        match kind {
            "setup" => {
                identity
                    .setup_files
                    .insert(".awman/changed.toml".into(), "old".into());
            }
            "context" => {
                identity.contexts.clear();
            }
            "image" => {
                *identity.images.values_mut().next().unwrap() = "sha256:previous".into();
            }
            "checkout" => {
                let mut plan: serde_json::Value = serde_json::from_str(&identity.plan).unwrap();
                plan["access"] = serde_json::json!("read_only");
                identity.plan = serde_json::to_string(&plan).unwrap();
            }
            "selection" => {
                previous.workflow_hash = "different mount selection".into();
            }
            "saved selection" => {
                identity.repository_scopes.clear();
            }
            _ => unreachable!(),
        }
        store(&f).save(&previous).unwrap();
        let (result, output, runtime) = run(&s, &f, options.clone()).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains(expected), "{kind}: {error}\n{output}");
        assert!(runtime.launches.lock().unwrap().is_empty(), "{kind}");
    }
    store(&f).save(&original).unwrap();
    write(
        f.pin.setup_root.path(),
        ".awman/scripts/setup.sh",
        "echo new setup\n",
    );
    let (result, _, runtime) = run(&s, &f, options).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("setup file changed"));
    assert!(runtime.launches.lock().unwrap().is_empty());
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_style_ambiguity_fails_before_review_or_launch_with_exact_references() {
    let s = crate::support::sandbox("command::project::workflow::integration::queued_style_ambiguity_fails_before_review_or_launch_with_exact_references");
    let f = project(&s);
    for b in &f.pin.bindings {
        write(
            &b.host_root,
            "aspec/work-items/0042-task.md",
            "# private body\n",
        );
    }
    let mut options = flags(Path::new("does-not-exist.toml"), true);
    options.work_item = Some("42".into());
    let (result, output, runtime) = run(&s, &f, options).await;
    let error = result.unwrap_err();
    assert_eq!(error.code(), "work_item_ambiguous");
    for expected in ["ambiguous", "project:local:42", "repo:web:local:42"] {
        assert!(output.contains(expected), "{output}");
    }
    assert!(runtime.launches.lock().unwrap().is_empty());
    for b in &f.pin.bindings {
        assert_eq!(f.git.list_worktrees(&b.host_root).unwrap().len(), 1);
    }
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn binding_revision_change_does_not_resume_old_progress_and_reports_why() {
    use awman::{
        command::project::{ops::ProjectOperations, session::BindingAuthorizer},
        data::project::{ProjectStore, RepoSlug},
    };
    let s = crate::support::sandbox("command::project::workflow::integration::binding_revision_change_does_not_resume_old_progress_and_reports_why");
    let mut f = project(&s);
    let path = write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        WORKFLOW,
    );
    let options = flags(&path, false);
    let (_, output, runtime) = run(&s, &f, options.clone()).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    let old_root = store(&f).dir();
    let store = ProjectStore::from_env(&f.env).unwrap();
    let record = store.find(f.pin.project_id).unwrap();
    let mut settings = record.settings.clone();
    settings.project.as_mut().unwrap().repos[1].slug = RepoSlug::parse("site").unwrap();
    std::fs::write(
        &record.config_path,
        serde_json::to_string_pretty(&settings).unwrap(),
    )
    .unwrap();
    let changed = store.find(f.pin.project_id).unwrap();
    let approved = ProjectOperations::new(&store, &f.git, &f.env, BindingAuthorizer::LocalOwner)
        .approve(f.pin.project_id, &changed.revision)
        .unwrap()
        .record;
    f.pin.bindings[1].slug = RepoSlug::parse("site").unwrap();
    f.pin.config_revision = approved.revision.clone();
    f.pin.metadata_digest = approved.metadata.digest();
    f.session.pin_project(f.pin.clone(), &approved).unwrap();
    write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        &WORKFLOW.replace("web", "site"),
    );
    let (_, output, runtime) = run(&s, &f, options).await;
    assert!(
        output.contains("was not resumed because the project's settings or repositories changed"),
        "{output}"
    );
    assert!(!old_root.exists());
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_source_content_and_repository_context_refuse_unattended_resume() {
    let s = crate::support::sandbox("command::project::workflow::integration::changed_source_content_and_repository_context_refuse_unattended_resume");
    let f = project(&s);
    let item = write(
        &f.pin.primary_binding().host_root,
        "aspec/work-items/0042-task.md",
        "# First version\n",
    );
    let path = write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        WORKFLOW,
    );
    let mut options = flags(&path, false);
    options.work_item = Some("project:42".into());
    let (_, output, runtime) = run(&s, &f, options.clone()).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    std::fs::write(&item, "# Changed version\n").unwrap();
    let (result, _, runtime) = run(&s, &f, options.clone()).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("work item content changed"));
    assert!(runtime.launches.lock().unwrap().is_empty());
    std::fs::write(&item, "# First version\n").unwrap();
    s.command("git")
        .arg("-C")
        .arg(&f.pin.bindings[1].host_root)
        .args([
            "remote",
            "add",
            "origin",
            "https://example.invalid/changed/context.git",
        ])
        .run()
        .assert_success();
    let (result, _, runtime) = run(&s, &f, options).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("repository context changed"));
    assert!(runtime.launches.lock().unwrap().is_empty());
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancellation_restores_a_local_snapshot_without_reading_its_original_source() {
    use awman::command::work_item::{
        prepare_frozen_work_item_input, restore_work_item_input, WorkItemDiscovery,
        WorkItemResolver,
    };
    use awman::data::message::{UserMessage, UserMessageSink};
    struct Sink;
    impl UserMessageSink for Sink {
        fn write_message(&mut self, _: UserMessage) {}
        fn replay_queued(&mut self) {}
    }
    let s = crate::support::sandbox("command::project::workflow::integration::cancellation_restores_a_local_snapshot_without_reading_its_original_source");
    let f = project(&s);
    let path = write(
        &f.pin.bindings[1].host_root,
        "aspec/work-items/0042-task.md",
        "# Original snapshot\n",
    );
    let resolver = WorkItemResolver::new(
        f.session.clone(),
        Arc::new(awman::engine::git::GitEngine::with_env(f.env.clone())),
    );
    let WorkItemDiscovery::Unique(candidate) = resolver
        .discover(Some("repo:web:42"), &mut Sink)
        .await
        .unwrap()
    else {
        panic!("one explicitly scoped candidate")
    };
    let input = prepare_frozen_work_item_input(&candidate.freeze(1), &f.session).unwrap();
    let context = input.context.clone();
    let first_file = input.private_file.as_ref().unwrap().path().to_path_buf();
    drop(input);
    assert!(!first_file.exists());
    std::fs::remove_file(path).unwrap();
    let restored = restore_work_item_input(&context, &f.session).unwrap();
    assert_eq!(restored.context, context);
    assert_eq!(
        std::fs::read_to_string(restored.private_file.as_ref().unwrap().path()).unwrap(),
        context.content
    );
    assert!(!f.pin.bindings.iter().any(|b| restored
        .private_file
        .as_ref()
        .unwrap()
        .path()
        .starts_with(&b.host_root)));
    let mut corrupt = context;
    corrupt.content.push_str("changed");
    assert!(restore_work_item_input(&corrupt, &f.session).is_err());
    drop(restored);
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_already_reviewed_snapshot_resumes_even_when_the_original_design_content_differs() {
    let s = crate::support::sandbox("command::project::workflow::integration::an_already_reviewed_snapshot_resumes_even_when_the_original_design_content_differs");
    let f = project(&s);
    write(
        &f.pin.primary_binding().host_root,
        "aspec/work-items/0042-task.md",
        "# Reviewed snapshot\n",
    );
    let path = write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        WORKFLOW,
    );
    let mut options = flags(&path, false);
    options.work_item = Some("project:42".into());
    let (_, output, runtime) = run(&s, &f, options.clone()).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    let mut state = saved(&f, Some("0042"));
    // A workflow keeps its original design hash after accepting changed
    // content in an interactive review. Its execution snapshot is current.
    state.work_item_content_hash = Some(awman::data::fs::hash::sha256_hex(b"original design"));
    store(&f).save(&state).unwrap();
    let (_, output, runtime) = run(&s, &f, options).await;
    assert_eq!(runtime.launches.lock().unwrap().len(), 1, "{output}");
    s.finish();
}

#[cfg(unix)] // named-project Git metadata mounts are Unix-only
#[tokio::test]
async fn static_and_dynamic_launches_resolve_dirty_secondary_sources() {
    for dynamic in [false, true] {
        let s = crate::support::sandbox("command::project::workflow::integration::static_and_dynamic_launches_resolve_dirty_secondary_sources");
        let f = project(&s);
        let primary = &f.pin.primary_binding().host_root;
        write(
            primary,
            "aspec/work-items/0042-change.md",
            "# Change\n\nUpdate both repositories.\n",
        );
        let secondary = &f
            .pin
            .bindings
            .iter()
            .find(|b| b.id != f.pin.primary)
            .unwrap()
            .host_root;
        write(secondary, "untracked.txt", "include this in the workflow\n");
        let workflow = write(
            f.pin.setup_root.path(),
            ".awman/workflows/integration.toml",
            WORKFLOW,
        );
        let mut options = flags(&workflow, true);
        options.work_item = Some("repo:api:local:42".into());
        options.dynamic = dynamic;
        if dynamic {
            options.workflow = None;
            options.leader = Some("codex::gpt-5".into());
        }
        let (_, output, runtime) = run(&s, &f, options).await;
        assert_eq!(
            runtime.launches.lock().unwrap().len(),
            1,
            "dynamic={dynamic}: {output}"
        );
        // The API's established dirty-source policy commits. It must apply
        // to every binding before even a dynamic leader can be built.
        assert!(f.git.is_clean(primary).unwrap(), "{output}");
        assert!(
            f.git.is_clean(secondary).unwrap(),
            "dynamic={dynamic}: {output}"
        );
        assert!(std::fs::read_to_string(secondary.join("untracked.txt"))
            .unwrap()
            .contains("include this"));
    }
}

/// Regression tests for #169: when a daemon-hosted named-project workflow
/// fails before setup completes or mid-step (after a container has launched),
/// it must not block on an unanswered post-workflow dialog while holding the
/// project run lease. A second invocation must be admitted right away while
/// the daemon frontend stays alive.
#[cfg(unix)] // named-project Git metadata mounts are Unix-only
async fn run_daemon_workflow_and_assert_lease_released(
    sandbox_name: &'static str,
    setup_exec_exit: i32,
    expect_setup_completed: bool,
) {
    use awman::command::commands::worktree_lifecycle::{
        ExistingWorktreeDecision, ProjectWorktreePlan,
    };
    use awman::command::dispatch::catalogue::{CommandCatalogue, FrontendKind};
    use awman::command::dispatch::parsed_input;
    use awman::command::instance::feeds::TabCommandFeeds;
    use awman::command::instance::frontend::{DialogChannels, InstanceCommandFrontend};
    use awman::data::workflow_state::WorkflowPhase;
    use awman::data::workspace::WorkspaceAccess;
    use awman::engine::agent_runtime::frontend::AgentIo;
    use awman::engine::container::runtime::ContainerRuntime;
    use awman::engine::git::GitEngine;
    use std::time::Duration;

    let mut s = crate::support::sandbox(sandbox_name);
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let fake_docker = s.install_fake(crate::support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&fake_docker);
    fake_docker
        .on(&["run"])
        .stdout("awman-setup-ctr\n")
        .exit(setup_exec_exit);
    fake_docker.on(&["exec"]).exit(setup_exec_exit);
    fake_docker.on(&["stop"]);
    fake_docker.on(&["rm"]);

    let f = project(&s);
    let workflow_body = r#"
title = "integration"

[[setup]]
type = "run_shell"
command = "echo setup"
abort_on_failure = true

[[step]]
name = "first"
prompt = "do work"
"#;
    let workflow_path = write(
        f.pin.setup_root.path(),
        ".awman/workflows/integration.toml",
        workflow_body,
    );
    let mut options = flags(&workflow_path, true);
    options.non_interactive = false;

    let runtime = Arc::new(chat_exec::Runtime::new());
    let mut engines = chat_exec::engines(&s, &f.session, runtime);
    engines.container_runtime = Some(Arc::new(ContainerRuntime::docker_in(f.env.clone())));

    let (dialog_req_tx, dialog_req_rx) = std::sync::mpsc::channel();
    // Keep the sender alive across the command just like TabRelay in the daemon.
    let (dialog_resp_tx, dialog_resp_rx) = std::sync::mpsc::channel();
    let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
    let feeds = TabCommandFeeds::new();
    let frontend = InstanceCommandFrontend::new(
        parsed_input::parse(
            "exec workflow integration.toml --worktree",
            CommandCatalogue::get(),
        )
        .unwrap(),
        DialogChannels::new(dialog_req_tx, dialog_resp_rx),
        AgentIo {
            stdout: stdout.clone(),
            stderr: stdout,
            stdin_tx,
            stdin_rx,
            resize: None,
            initial_size: None,
        },
        feeds,
    )
    .with_kind(FrontendKind::ENGINE_LOCAL)
    .with_input_available(true);

    let post_workflow_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen_flag = Arc::clone(&post_workflow_seen);
    let _responder = std::thread::spawn(move || {
        while let Ok(req) = dialog_req_rx.recv() {
            let desc = format!("{req:?}");
            if desc.contains("Keep") && desc.contains("Discard") {
                seen_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                // Intentionally leave the post-workflow Keep/Discard/Merge dialog
                // unanswered, keeping dialog_resp_tx alive like TabRelay does.
                let _keep = dialog_resp_tx;
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
            match &req {
                awman::data::dialog::DialogRequest::Custom { keys, .. } => {
                    if let Some((key, _)) = keys.first() {
                        let _ = dialog_resp_tx.send(awman::data::dialog::DialogResponse::Char(*key));
                    }
                }
                awman::data::dialog::DialogRequest::Review(review) => {
                    if let Some((key, _)) = review.keys.first() {
                        let _ = dialog_resp_tx.send(awman::data::dialog::DialogResponse::Char(*key));
                    }
                }
                _ => {
                    let _ = dialog_resp_tx.send(awman::data::dialog::DialogResponse::Dismissed);
                }
            }
        }
    });

    let first = tokio::time::timeout(
        Duration::from_secs(10),
        ExecWorkflowCommand::new(options.clone(), engines.clone(), f.session.clone())
            .run_with_frontend(Box::new(frontend)),
    )
    .await
    .expect("daemon-hosted failed workflow must not hang on a post-workflow dialog while holding the run lease");

    assert!(
        !post_workflow_seen.load(std::sync::atomic::Ordering::SeqCst),
        "failed named-project workflow must not emit a blocking post-workflow dialog"
    );
    assert!(
        !matches!(first.as_ref().map(|o| o.exit_code), Ok(Some(0))),
        "failed workflow must not succeed: {first:?}"
    );

    // The run lease must already be released so a second invocation is admitted
    // while the daemon frontend/relay stays alive.
    let naming = awman::command::commands::checkout_naming::CheckoutNameInputs::workflow(
        None,
        &workflow_path,
        Default::default(),
    );
    let plan = ProjectWorktreePlan::new(
        Arc::new(GitEngine::with_env(f.env.clone())),
        &f.pin,
        uuid::Uuid::new_v4(),
        &naming,
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let worktree_root = plan.primary().unwrap().worktree_path().to_path_buf();
    let state = WorkflowStateStore::at_git_root(
        project_state_root(&f.env, &f.pin, &worktree_root).unwrap(),
    )
    .load_for_key(None, "integration")
    .unwrap()
    .expect("saved workflow state for worktree run");
    assert_eq!(state.current_phase, WorkflowPhase::Done);
    assert_eq!(state.setup_completed, expect_setup_completed);
    assert!(state.completed_steps.is_empty());

    let lease = plan.lease();
    assert!(
        lease.is_ok(),
        "second invocation must be admitted after failure: {:?}",
        lease.err()
    );
    drop(lease);

    // Also verify a second command invocation is not refused with WorkflowRunInProgress.
    let mut resume_options = options;
    resume_options.on_existing_worktree = Some(ExistingWorktreeDecision::Resume);
    let (second, _, _) = run(&s, &f, resume_options).await;
    assert!(
        !matches!(
            &second,
            Err(CommandError::ProjectUnavailable { code, .. })
                if *code == awman::data::project::ProjectErrorCode::WorkflowRunInProgress
        ),
        "second invocation must not fail with WorkflowRunInProgress: {second:?}"
    );
    s.finish();
}

#[cfg(unix)] // named-project Git metadata mounts are Unix-only
#[tokio::test(flavor = "multi_thread")]
async fn daemon_failed_workflow_before_setup_completes_releases_run_lease() {
    run_daemon_workflow_and_assert_lease_released(
        "command::project::workflow::integration::daemon_failed_workflow_before_setup_completes_releases_run_lease",
        1,
        false,
    )
    .await;
}

#[cfg(unix)] // named-project Git metadata mounts are Unix-only
#[tokio::test(flavor = "multi_thread")]
async fn daemon_failed_workflow_mid_step_releases_run_lease() {
    run_daemon_workflow_and_assert_lease_released(
        "command::project::workflow::integration::daemon_failed_workflow_mid_step_releases_run_lease",
        0,
        true,
    )
    .await;
}
