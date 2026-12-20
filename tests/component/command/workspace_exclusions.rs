//! Production launch boundaries against the private recording runtime.
use super::*;
use awman::data::config::overlays::{OverlaySource, TypedOverlay};
use awman::data::message::RecordingMessageSink;
use awman::engine::agent::AgentRunOptions;

fn configure(f: &mut Fixture, s: &TestSandbox, dirs: &[&str], overlays: Vec<String>) {
    ConfigTree::new()
        .repo(json!({"workspace":{"excludedDirs":dirs},"overlays":overlays}))
        .write(s, Some(f.session.git_root()));
    f.session = Session::open_at_git_root(
        f.session.git_root().into(),
        f.session.git_root().into(),
        SessionOpenOptions {
            env: Some(support::env_snapshot(s)),
            ..Default::default()
        },
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_prompt_and_workflow_refuse_the_same_rule_before_setup_or_build() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::chat_prompt_and_workflow_refuse_the_same_rule_before_setup_or_build");
    let mut f = fixture(&s, "refusal", WITH_SETUP, true);
    // Setup is a local workflow policy; the shared fixture normally uses
    // lease confinement, whose independent policy forbids phases.
    f.engines.agent_engine = Arc::new(AgentEngine::new(
        f.engines.overlay_engine.clone(),
        f.runtime.clone(),
    ));
    f.engines.lease_workflow_review = None;
    let docker = s.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    f.engines.container_runtime = Some(Arc::new(
        awman::engine::container::ContainerRuntime::docker_in(f.session.env().clone()),
    ));
    std::fs::create_dir(f.session.git_root().join("node_modules")).unwrap();
    configure(&mut f, &s, &["node_modules"], vec![]);
    let (chat, _) = run_chat(&f, WorkspaceAccess::ReadWrite, false).await;
    let (prompt, _) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    let (workflow, _) = run_workflow(&f, WorkspaceAccess::ReadWrite, false, false).await;
    let texts = [chat, prompt, workflow].map(|r| r.unwrap_err().to_string());
    for text in &texts {
        for part in [
            "workspace.excludedDirs",
            "node_modules",
            "repo scope",
            "binding",
            "runtime",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }
    assert_eq!(texts[0], texts[1]);
    assert_eq!(f.builds(), 0, "no agent or phase reaches the runtime");
    assert_eq!(
        std::fs::read_dir(f.session.git_root().join("node_modules"))
            .unwrap()
            .count(),
        0
    );
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_conflict_warns_once_even_when_capability_refuses() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::configured_conflict_warns_once_even_when_capability_refuses");
    let mut f = fixture(&s, "warnings", ONE_STEP, true);
    let host = f.session.git_root().join("node_modules");
    std::fs::create_dir(&host).unwrap();
    configure(
        &mut f,
        &s,
        &["node_modules"],
        vec![format!("dir({}:/alias)", host.display())],
    );
    let (result, events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("workspace.excludedDirs"));
    assert_eq!(
        events.matches("Skipped configured overlay").count(),
        1,
        "{events}"
    );
    assert_eq!(f.builds(), 0);
    s.finish();
}

#[test]
fn linked_checkout_uses_invoking_rules_and_each_retry_observes_fresh_identities() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::linked_checkout_uses_invoking_rules_and_each_retry_observes_fresh_identities");
    let mut f = fixture(&s, "source", ONE_STEP, true);
    configure(&mut f, &s, &["node_modules"], vec![]);
    let linked = s.work().join("linked");
    f.engines
        .git_engine
        .create_worktree(f.session.git_root(), &linked, "linked")
        .unwrap();
    std::fs::create_dir(linked.join("node_modules")).unwrap();
    // The checkout's own file can neither add nor drop the invoker's rules,
    // and pinning them leaves its unrelated settings in place.
    std::fs::create_dir_all(linked.join(".awman")).unwrap();
    std::fs::write(
        linked.join(".awman/config.json"),
        r#"{"workspace":{"excludedDirs":["checkout-only"]},"overlays":["env(CHECKOUT_ONLY)"]}"#,
    )
    .unwrap();
    let selected = Session::open_worktree_for(linked.clone(), linked.clone(), &f.session).unwrap();
    assert_eq!(
        selected.workspace_exclusion_declarations().unwrap(),
        f.session.workspace_exclusion_declarations().unwrap()
    );
    assert_eq!(
        selected.effective_config().layers().repo.overlays,
        Some(vec!["env(CHECKOUT_ONLY)".to_owned()])
    );
    let engine = AgentEngine::new(f.engines.overlay_engine.clone(), f.runtime.clone())
        .with_workspace_exclusion_session(f.session.clone());
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    let first = engine
        .agent_workspace_exclusions(&selected, &agent, &AgentRunOptions::default())
        .unwrap();
    assert_eq!(
        first.plans()[0].host_root().canonicalize().unwrap(),
        linked.canonicalize().unwrap()
    );
    assert_eq!(
        first.plans()[0].targets()[0].guest_target(),
        std::path::Path::new("/workspace/node_modules")
    );
    std::fs::rename(linked.join("node_modules"), linked.join("old-modules")).unwrap();
    std::fs::create_dir(linked.join("node_modules")).unwrap();
    assert!(first.plans()[0].verify_sources().is_err());
    let retry = engine
        .agent_workspace_exclusions(&selected, &agent, &AgentRunOptions::default())
        .unwrap();
    retry.plans()[0].verify_sources().unwrap();
    assert_ne!(first.plans(), retry.plans());
    assert!(engine.require_workspace_exclusions(&retry).is_err());
    s.finish();
}

#[test]
fn explicit_override_has_one_warning_and_does_not_persist_to_the_next_launch() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::explicit_override_has_one_warning_and_does_not_persist_to_the_next_launch");
    let mut f = fixture(&s, "override", ONE_STEP, true);
    std::fs::create_dir(f.session.git_root().join("node_modules")).unwrap();
    configure(&mut f, &s, &["node_modules"], vec![]);
    let expression = format!(
        "dir({}:/workspace/node_modules)",
        f.session.git_root().join("node_modules").display()
    );
    let overlay =
        awman::data::config::overlays::parse_overlay_list_with_env(&expression, f.session.env())
            .unwrap()
            .remove(0);
    let collected = f
        .session
        .collected_overlays_from(vec![overlay], OverlaySource::Cli, None, None)
        .unwrap();
    let mut run = AgentRunOptions::default();
    awman::command::commands::launch_policy::apply_collected_overlays(collected, &mut run);
    let agent = awman::data::session::AgentName::new("claude").unwrap();
    let resolution = f
        .engines
        .agent_engine
        .agent_workspace_exclusions(&f.session, &agent, &run)
        .unwrap();
    assert!(resolution.plans().is_empty());
    assert_eq!(resolution.warnings().len(), 1);
    let mut sink = RecordingMessageSink::default();
    resolution.report_warnings(&mut sink);
    assert_eq!(sink.all().len(), 1);
    assert!(sink.all()[0].text.contains("for this launch only"));
    assert!(sink.all()[0].text.contains("node_modules"));
    let next = f
        .engines
        .agent_engine
        .agent_workspace_exclusions(&f.session, &agent, &AgentRunOptions::default())
        .unwrap();
    assert_eq!(next.plans().len(), 1);
    assert!(next.warnings().is_empty());
    assert!(run
        .overlay_declarations
        .iter()
        .any(|s| matches!(s.overlay, TypedOverlay::Directory(_))));
    s.finish();
}

/// The production prompt launch (admission, build and its recovery loop)
/// delivers the launch-only override once, mounts the requested mapping and
/// leaves the saved rule in force for the next launch.
#[tokio::test(flavor = "multi_thread")]
async fn explicit_whole_target_override_launches_once_with_one_sink_warning_and_restores_next() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::explicit_whole_target_override_launches_once_with_one_sink_warning_and_restores_next");
    let mut f = fixture(&s, "override-launch", ONE_STEP, true);
    let host = f.session.git_root().join("node_modules");
    std::fs::create_dir(&host).unwrap();
    std::fs::write(host.join("host.txt"), "host").unwrap();
    configure(&mut f, &s, &["node_modules"], vec![]);
    let expression = format!("dir({}:/workspace/node_modules)", host.display());
    let launch = |overlay: Vec<String>| {
        let bus = EventBus::new(1024);
        let mut log = bus.subscribe_log();
        let frontend = ApiDispatchFrontend::new("exec prompt", &[], bus.sender());
        let mut flags = prompt_flags(false);
        flags.session.overlay = overlay;
        let command = ExecPromptCommand::new(flags, f.engines.clone(), f.session.clone());
        async move {
            let result = command.run_with_frontend(Box::new(frontend)).await;
            (result.map(|_| ()), drain(&mut log))
        }
    };
    let (result, events) = launch(vec![expression.clone()]).await;
    // The recording runtime stops every launch after capturing its options.
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("captured by test runtime"),
        "the override reaches the runtime build"
    );
    assert_eq!(
        events.matches("for this launch only").count(),
        1,
        "{events}"
    );
    assert_eq!(events.matches("Skipped configured overlay").count(), 0);
    let launches = f.launches();
    assert_eq!(launches.len(), 1);
    assert!(
        launches[0]
            .overlays
            .iter()
            .any(|(guest, _)| guest == "/workspace/node_modules"),
        "{:?}",
        launches[0].overlays
    );
    // Nothing was saved: the next launch without the flag applies the rule
    // again, and every runtime still refuses it before building.
    let (next, next_events) = launch(vec![]).await;
    assert!(next
        .unwrap_err()
        .to_string()
        .contains("workspace.excludedDirs"));
    assert!(
        !next_events.contains("for this launch only"),
        "{next_events}"
    );
    assert_eq!(f.builds(), 1);
    assert_eq!(
        std::fs::read_to_string(host.join("host.txt")).unwrap(),
        "host"
    );
    assert!(
        !std::fs::read_to_string(f.session.git_root().join(".awman/config.json"))
            .unwrap()
            .contains("/workspace/node_modules")
    );
    s.finish();
}

#[test]
fn both_overlay_flag_spellings_override_a_configured_duplicate_and_preserve_siblings() {
    use awman::data::message::MessageLevel;
    for flag in ["-o", "--overlay"] {
        let s = support::sandbox("command::read_only_workspace::workspace_exclusions::both_overlay_flag_spellings_override_a_configured_duplicate_and_preserve_siblings");
        let mut f = fixture(&s, "flags", ONE_STEP, true);
        for name in ["node_modules", "vendor"] {
            std::fs::create_dir(f.session.git_root().join(name)).unwrap();
        }
        let expression = format!(
            "dir({}:/workspace/node_modules)",
            f.session.git_root().join("node_modules").display()
        );
        configure(
            &mut f,
            &s,
            &["node_modules", "vendor"],
            vec![expression.clone()],
        );
        let parsed = CommandCatalogue::get()
            .parse_raw_args(&["exec", "prompt"], &[flag.into(), expression.clone()])
            .unwrap();
        let explicit = parsed.flag_strings("overlay");
        assert_eq!(explicit, [expression]);
        let overlays = awman::data::config::overlays::parse_overlay_list_with_env(
            &explicit.join(","),
            f.session.env(),
        )
        .unwrap();
        let collected = f
            .session
            .collected_overlays_from(overlays, OverlaySource::Cli, None, None)
            .unwrap();
        let mut run = AgentRunOptions::default();
        awman::command::commands::launch_policy::apply_collected_overlays(collected, &mut run);
        let agent = awman::data::session::AgentName::new("claude").unwrap();
        let result = f
            .engines
            .agent_engine
            .agent_workspace_exclusions(&f.session, &agent, &run)
            .unwrap();
        let mut sink = RecordingMessageSink::default();
        result.report_warnings(&mut sink);
        assert_eq!(sink.all().len(), 1);
        assert_eq!(sink.all()[0].level, MessageLevel::Warning);
        assert!(sink.all()[0].text.contains("node_modules"));
        assert!(sink.all()[0].text.contains("for this launch only"));
        assert_eq!(result.directories().len(), 1);
        assert_eq!(
            result.directories()[0].host().canonicalize().unwrap(),
            f.session
                .git_root()
                .join("node_modules")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(
            result.directories()[0].guest(),
            std::path::Path::new("/workspace/node_modules")
        );
        assert_eq!(result.plans()[0].targets().len(), 1);
        assert_eq!(result.plans()[0].targets()[0].relative().as_str(), "vendor");
        let mut next_run = AgentRunOptions::default();
        awman::command::commands::launch_policy::apply_collected_overlays(
            f.session.collected_overlays(vec![], None, None).unwrap(),
            &mut next_run,
        );
        let next = f
            .engines
            .agent_engine
            .agent_workspace_exclusions(&f.session, &agent, &next_run)
            .unwrap();
        assert_eq!(next.plans()[0].targets().len(), 2);
        assert!(next.directories().is_empty());
        assert_eq!(
            next.warnings().len(),
            1,
            "the saved overlay loses on the next launch"
        );
        s.finish();
    }
}

#[test]
fn configured_conflicts_from_both_config_file_orders_reach_the_recording_sink_once() {
    for overlay_global in [false, true] {
        let s = support::sandbox("command::read_only_workspace::workspace_exclusions::configured_conflicts_from_both_config_file_orders_reach_the_recording_sink_once");
        let mut f = fixture(&s, "config-order", ONE_STEP, true);
        let host = f.session.git_root().join("node_modules");
        std::fs::create_dir(&host).unwrap();
        let overlay = json!({"overlays":[format!("dir({}:/alias)", host.display())]});
        let exclusion = json!({"workspace":{"excludedDirs":["node_modules"]}});
        let (global, repo) = if overlay_global {
            (overlay, exclusion)
        } else {
            (exclusion, overlay)
        };
        ConfigTree::new()
            .global(global)
            .repo(repo)
            .write(&s, Some(f.session.git_root()));
        f.session = Session::open_at_git_root(
            f.session.git_root().into(),
            f.session.git_root().into(),
            SessionOpenOptions {
                env: Some(support::env_snapshot(&s)),
                ..Default::default()
            },
        )
        .unwrap();
        let mut run = AgentRunOptions::default();
        awman::command::commands::launch_policy::apply_collected_overlays(
            f.session.collected_overlays(vec![], None, None).unwrap(),
            &mut run,
        );
        let result = f
            .engines
            .agent_engine
            .agent_workspace_exclusions(
                &f.session,
                &awman::data::session::AgentName::new("claude").unwrap(),
                &run,
            )
            .unwrap();
        assert!(result.directories().is_empty());
        assert_eq!(result.plans()[0].targets().len(), 1);
        let mut sink = RecordingMessageSink::default();
        result.report_warnings(&mut sink);
        assert_eq!(sink.all().len(), 1);
        assert!(sink.all()[0].text.contains("Skipped configured overlay"));
        assert!(sink.all()[0].text.contains("node_modules"));
        assert!(
            sink.all()[0].text.contains("exclusion is kept"),
            "{}",
            sink.all()[0].text
        );
        s.finish();
    }
}

#[test]
fn standalone_and_current_directory_mounts_root_global_targets_independently_of_cwd() {
    for current_directory in [false, true] {
        let s = support::sandbox("command::read_only_workspace::workspace_exclusions::standalone_and_current_directory_mounts_root_global_targets_independently_of_cwd");
        let mut f = fixture(&s, "default-root", ONE_STEP, true);
        let parent = f.session.git_root().to_path_buf();
        let selected = if current_directory {
            parent.join("selected")
        } else {
            parent.clone()
        };
        std::fs::create_dir_all(selected.join("app/node_modules")).unwrap();
        std::fs::create_dir_all(selected.join("src")).unwrap();
        std::fs::write(selected.join("app/host-only"), "host").unwrap();
        ConfigTree::new().global(json!({"workspace":{"excludedDirs":["app/node_modules"],"excludedFiles":["app/host-only"]}})).write(&s,None);
        let opts = SessionOpenOptions {
            env: Some(support::env_snapshot(&s)),
            ..Default::default()
        };
        f.session = if current_directory {
            Session::open_at_directory_root(selected.clone(), opts)
        } else {
            Session::open_at_git_root(selected.join("src"), selected.clone(), opts)
        }
        .unwrap();
        let result = f
            .engines
            .agent_engine
            .agent_workspace_exclusions(
                &f.session,
                &awman::data::session::AgentName::new("claude").unwrap(),
                &AgentRunOptions::default(),
            )
            .unwrap();
        assert_eq!(result.plans().len(), 1);
        assert_eq!(
            result.plans()[0].host_root().canonicalize().unwrap(),
            selected.canonicalize().unwrap()
        );
        assert_eq!(
            result.plans()[0]
                .targets()
                .iter()
                .map(|t| t.guest_target().display().to_string())
                .collect::<Vec<_>>(),
            ["/workspace/app/node_modules", "/workspace/app/host-only"]
        );
        assert!(result.warnings().is_empty());
        s.finish();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn frontend_profiles_share_errors_and_warning_delivery() {
    use awman::command::dispatch::catalogue::FrontendKind;
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::frontend_profiles_share_errors_and_warning_delivery");
    let mut f = fixture(&s, "frontends", ONE_STEP, true);
    let host = f.session.git_root().join("node_modules");
    std::fs::create_dir(&host).unwrap();
    configure(
        &mut f,
        &s,
        &["node_modules"],
        vec![format!("dir({}:/alias)", host.display())],
    );
    let mut errors = Vec::new();
    for kind in [
        FrontendKind::Cli,
        FrontendKind::Tui,
        FrontendKind::WORKER_LOCAL,
    ] {
        let bus = EventBus::new(128);
        let mut log = bus.subscribe_log();
        let frontend = ApiDispatchFrontend::for_frontend("exec prompt", &[], bus.sender(), kind);
        let result =
            ExecPromptCommand::new(prompt_flags(false), f.engines.clone(), f.session.clone())
                .run_with_frontend(Box::new(frontend))
                .await;
        let error = result.unwrap_err();
        errors.push((error.code().to_owned(), error.to_string()));
        let events = drain(&mut log);
        assert_eq!(
            events.matches("Skipped configured overlay").count(),
            1,
            "{kind:?}: {events}"
        );
    }
    assert_eq!(errors[0], errors[1]);
    assert_eq!(errors[0], errors[2]);
    assert_eq!(f.builds(), 0);
    s.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn builtin_and_daemon_refuse_before_container_creation() {
    use crate::support::backend::{Backend, BackendKind};
    let mut traces = Vec::new();
    for kind in [BackendKind::Builtin, BackendKind::Daemon] {
        let s = support::sandbox("command::read_only_workspace::workspace_exclusions::builtin_and_daemon_refuse_before_container_creation");
        ConfigTree::new().global(json!({"runtime":{"kind":"docker"}, "agents":{"auth":{"refresh":{"enabled":false}}}})).write(&s, None);
        let host_agents =
            ["claude", "codex"].map(|agent| s.install_fake(support::fake_cli_exe(), agent));
        let docker = s.install_fake(support::fake_cli_exe(), "docker");
        awman_test_support::fakes::docker_cli_baseline(&docker);
        let backend = Backend::start(kind, &s).await;
        let repo = RepoBuilder::new(&s, "excluded")
            .file("node_modules/host.txt", "host content")
            .file(
                ".awman/config.json",
                r#"{"workspace":{"excludedDirs":["node_modules"]}}"#,
            )
            .init();
        ConfigTree::new()
            .repo(json!({"workspace":{"excludedDirs":["node_modules"]},
            "overlays":[format!("dir({}:/alias)",repo.path().join("node_modules").display())]}))
            .write(&s, Some(repo.path()));
        let mut env = backend.env();
        for key in ["TMPDIR", "TMP", "TEMP"] {
            env.set(key, s.root());
        }
        let out = support::awman(&s)
            .envs(&env)
            .args(["exec", "prompt", "--agent", "claude", "--headless", "look"])
            .current_dir(repo.path())
            .run();
        assert_ne!(out.exit, awman_test_support::Exit::Code(0));
        let text = format!("{}{}", out.stdout_text(), out.stderr_text());
        assert_eq!(
            text.matches("Skipped configured overlay").count(),
            1,
            "{kind:?}: {text}"
        );
        for part in [
            "workspace.excludedDirs",
            "node_modules",
            "repo scope",
            "binding",
        ] {
            assert!(text.contains(part), "{kind:?}: {text}");
        }
        assert!(
            docker.calls().iter().all(|call| !matches!(
                call.argv.first().map(String::as_str),
                Some("run" | "create" | "start")
            )),
            "{:?}",
            docker.calls()
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("node_modules/host.txt")).unwrap(),
            "host content"
        );
        traces.push(
            ["workspace.excludedDirs", "node_modules", "repo scope"]
                .map(|part| text.contains(part)),
        );
        crate::command::scenarios::assert_no_host_agents(&host_agents);
        backend.shutdown().await;
        s.finish();
    }
    assert_eq!(traces[0], traces[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn unmatched_global_rules_keep_final_mount_options_and_output_unchanged() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::unmatched_global_rules_keep_final_mount_options_and_output_unchanged");
    let mut f = fixture(&s, "global-miss", ONE_STEP, true);
    let (_, before_events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    ConfigTree::new().global(json!({"agents":{"auth":{"refresh":{"enabled":false}}},"workspace":{"excludedDirs":["node_modules"],"excludedFiles":["host-only.txt"]}})).write(&s, None);
    f.session = Session::open_at_git_root(
        f.session.git_root().into(),
        f.session.git_root().into(),
        SessionOpenOptions {
            env: Some(support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let (_, after_events) = run_prompt(&f, WorkspaceAccess::ReadWrite, false, None).await;
    let launches = f.launches();
    assert_eq!(launches.len(), 2, "{before_events}\n{after_events}");
    for launch in &launches {
        assert!(launch.tmpfs.is_empty());
        assert!(!launch.read_only_workspace);
        assert!(!launch.allow_docker);
    }
    assert_eq!(launches[0].overlays, launches[1].overlays);
    assert!(
        !after_events.contains("workspace.excluded"),
        "{after_events}"
    );
    assert!(
        !after_events.contains("Skipped configured overlay"),
        "{after_events}"
    );
    assert!(!f.session.git_root().join("node_modules").exists());
    assert!(!f.session.git_root().join("host-only.txt").exists());
    let payloads = |events: &str| {
        serde_json::Deserializer::from_str(events)
            .into_iter::<serde_json::Value>()
            .map(|v| v.unwrap()["payload"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        payloads(&before_events),
        payloads(&after_events),
        "unmatched rules leave every output payload unchanged"
    );
    s.finish();
}

/// Unix phases mount the checkout at its host spelling; an agent-only
/// override must not silently authorize the setup or teardown view.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn phase_views_are_preflighted_even_when_the_agent_view_is_overridden() {
    let s = support::sandbox("command::read_only_workspace::workspace_exclusions::phase_views_are_preflighted_even_when_the_agent_view_is_overridden");
    let docker = s.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    for phase in ["setup", "teardown"] {
        let workflow = format!("title = 'phase'\n[[{phase}]]\ntype = 'run_shell'\ncommand = 'true'\n[[step]]\nname = 'run'\nprompt = 'look'\n");
        let mut f = fixture(&s, phase, &workflow, true);
        f.engines.agent_engine = Arc::new(AgentEngine::new(
            f.engines.overlay_engine.clone(),
            f.runtime.clone(),
        ));
        f.engines.lease_workflow_review = None;
        f.engines.container_runtime = Some(Arc::new(
            awman::engine::container::ContainerRuntime::docker_in(f.session.env().clone()),
        ));
        let host = f.session.git_root().join("node_modules");
        std::fs::create_dir(&host).unwrap();
        configure(&mut f, &s, &["node_modules"], vec![]);
        let mut flags = workflow_flags(false, false);
        flags.overlay = vec![format!("dir({}:/workspace/node_modules)", host.display())];
        let bus = EventBus::new(128);
        let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
        let result = ExecWorkflowCommand::new(flags, f.engines.clone(), f.session.clone())
            .run_with_frontend(Box::new(frontend))
            .await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains(&host.display().to_string()),
            "{phase}: {error}"
        );
        assert!(error.contains("workspace.excludedDirs"), "{phase}: {error}");
        assert_eq!(
            f.builds(),
            0,
            "{phase}: the whole workflow must refuse before setup or its first agent"
        );
    }
    s.finish();
}
