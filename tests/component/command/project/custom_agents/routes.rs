//! Caller boundaries that rejoin the common admitted custom-agent builder.
use super::*;

struct ReleaseHeldFake(awman_test_support::fakes::FakeCli);

impl Drop for ReleaseHeldFake {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[test]
fn held_fake_is_released_when_a_fixture_unwinds() {
    let s = crate::support::sandbox(
        "command::project::custom_agents::routes::held_fake_is_released_when_a_fixture_unwinds",
    );
    let fake = s.install_fake(crate::support::fake_cli_exe(), "docker");
    fake.on(&["fixture-hold"]).hold_until_released();
    let mut child = s.command("docker").arg("fixture-hold").spawn();
    fake.wait_until_held(std::time::Duration::from_secs(5));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _release = ReleaseHeldFake(fake.clone());
        panic!("controlled fixture failure");
    }));
    assert!(caught.is_err());
    assert_eq!(
        child.wait(std::time::Duration::from_secs(5)),
        awman_test_support::process::Exit::Code(0)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn work_item_input_keeps_setup_authority_and_reaches_the_custom_prompt() {
    let w = world("command::project::custom_agents::routes::work_item_input_keeps_setup_authority_and_reaches_the_custom_prompt");
    let record = w.create("Pi work item", SetupSource::Project);
    define(&w, &record.dir, PI);
    let items = record.dir.join("aspec/work-items");
    std::fs::create_dir_all(&items).unwrap();
    std::fs::write(
        items.join("0042-project.md"),
        "# Project task\n\nPROJECT_ITEM_SENTINEL\n",
    )
    .unwrap();
    // The same number in a repository must never shadow project-owned input.
    let other = w.api.join("aspec/work-items");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(
        other.join("0042-wrong.md"),
        "# Wrong task\nREPOSITORY_ITEM_SENTINEL",
    )
    .unwrap();
    let mut tab = w.tab(record.metadata.id, None, None);
    tab.add_overrides(awman::data::config::ConfigOverrides::new(vec![(
        "workItems.dir".into(),
        serde_json::json!(items),
    )]))
    .unwrap();
    let session = shared(tab);
    let outcome = run(
        &w,
        &session,
        "exec prompt",
        &[
            "--agent",
            "pi",
            "--work-item",
            "project:local:42",
            "implement faithfully",
        ],
    )
    .await;
    outcome.ran.succeeded();
    assert_eq!(outcome.agents.len(), 1);
    let delivered = &outcome.agents[0];
    assert_delivered(
        &w,
        delivered,
        Some(&record.dir),
        "/workspace/repos/api",
        None,
    );
    assert!(
        delivered.prompt.contains("PROJECT_ITEM_SENTINEL"),
        "{}",
        delivered.prompt
    );
    assert!(delivered.prompt.contains("implement faithfully"));
    assert!(!delivered.prompt.contains("REPOSITORY_ITEM_SENTINEL"));
    let missing = run(
        &w,
        &session,
        "exec prompt",
        &["--agent", "pi", "--work-item", "9999"],
    )
    .await;
    assert!(missing.ran.result.is_err());
    assert!(missing.ran.launches.is_empty());
    assert!(missing.ran.builds.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_custom_steps_keep_independent_repository_views() {
    let w = world("command::project::custom_agents::routes::parallel_custom_steps_keep_independent_repository_views");
    let record = w.create("Pi parallel", SetupSource::PrimaryRepo);
    define(&w, &w.api, PI);
    let session = shared(w.tab(record.metadata.id, None, None));
    let path = w.s.work().join("parallel.toml");
    std::fs::write(
        &path,
        r#"agent = "pi"
[[step]]
name = "api"
prompt = "API task"
repo = "api"
repos = ["api"]
[[step]]
name = "web"
prompt = "WEB task"
repo = "web"
repos = ["web"]
read_only_workspace = true
"#,
    )
    .unwrap();
    let outcome = run(&w, &session, "exec workflow", &[path.to_str().unwrap()]).await;
    outcome.ran.succeeded();
    assert_eq!(outcome.agents.len(), 2, "{}", outcome.ran.output);
    for (slug, excluded, task, ro) in [
        ("api", "web", "API task", false),
        ("web", "api", "WEB task", true),
    ] {
        let cwd = format!("/workspace/repos/{slug}");
        let agent = outcome.agents.iter().find(|a| a.launch.cwd == cwd).unwrap();
        assert!(agent.launch.mounts.contains_key(&cwd));
        assert_eq!(agent.launch.read_only(&cwd), ro);
        assert!(!agent
            .launch
            .mounts
            .contains_key(&format!("/workspace/repos/{excluded}")));
        assert_eq!(agent.prompt.matches(CONTEXT_HEADING).count(), 1);
        assert!(agent.prompt.trim_end().ends_with(&format!("\n---\n{task}")));
        assert!(!agent
            .prompt
            .contains(&format!("\"path\":\"/workspace/repos/{excluded}\"")));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn phase_remediation_delivers_failure_context_and_the_selected_project_view() {
    let w = world("command::project::custom_agents::routes::phase_remediation_delivers_failure_context_and_the_selected_project_view");
    let record = w.create("Pi remediation", SetupSource::PrimaryRepo);
    define(&w, &w.api, PI);
    // Only phase commands fail. Agent invocations still exit successfully.
    w.docker
        .on(&["exec"])
        .stderr("PHASE_FAILURE_SENTINEL\n")
        .exit(7);
    let session = shared(w.tab(record.metadata.id, None, None));
    let path = w.s.work().join("remediation.toml");
    std::fs::write(
        &path,
        r#"agent = "pi"
[[step]]
name = "main"
prompt = "normal task"
[[teardown]]
type = "run_shell"
command = "false"
repo = "web"
repos = ["web"]
[teardown.on_failure]
agent = "pi"
prompt = "repair the failed shell"
max_attempts = 1
"#,
    )
    .unwrap();
    let outcome = run(&w, &session, "exec workflow", &[path.to_str().unwrap()]).await;
    assert_eq!(
        outcome.agents.len(),
        2,
        "{:?}\n{}",
        outcome.ran.result,
        outcome.ran.output
    );
    let repair = &outcome.agents[1];
    assert_eq!(repair.launch.cwd, "/workspace/repos/web");
    assert!(!repair.launch.mounts.contains_key("/workspace/repos/api"));
    assert_eq!(repair.prompt.matches(CONTEXT_HEADING).count(), 1);
    assert!(repair.prompt.contains("repair the failed shell"));
    // The failure transcript must be readable at the path the prompt names.
    let (guest, (host, ro)) = repair
        .launch
        .mounts
        .iter()
        .find(|(_, (host, _))| {
            host.is_dir()
                && std::fs::read_dir(host)
                    .unwrap()
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().contains("failure"))
        })
        .expect("failure transcript mount");
    assert!(*ro);
    assert!(repair.prompt.contains(guest));
    let transcript = std::fs::read_dir(host)
        .unwrap()
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().contains("failure"))
        .unwrap();
    assert!(std::fs::read_to_string(transcript.path())
        .unwrap()
        .contains("PHASE_FAILURE_SENTINEL"));
}

#[cfg(unix)] // named-project worktrees are Unix-only (named projects are unsupported on Windows)
#[tokio::test(flavor = "multi_thread")]
async fn dynamic_custom_leader_and_generated_workflow_share_context_and_checkout_authority() {
    let w = world("command::project::custom_agents::routes::dynamic_custom_leader_and_generated_workflow_share_context_and_checkout_authority");
    let record = w.create("Pi dynamic", SetupSource::PrimaryRepo);
    define(&w, &w.api, &format!("{PI}[modes]\nyolo = ['--yolo']\n"));
    let items = w.api.join("aspec/work-items");
    std::fs::create_dir_all(&items).unwrap();
    std::fs::write(
        items.join("0001-dynamic.md"),
        "# Dynamic task\n\nChange both repositories.\n",
    )
    .unwrap();
    w.git()
        .commit_all_logged(
            &w.api,
            "custom definition and input",
            &mut awman::data::message::RecordingMessageSink::default(),
        )
        .unwrap();
    w.git()
        .commit_all_logged(
            &w.web,
            "secondary marker",
            &mut awman::data::message::RecordingMessageSink::default(),
        )
        .unwrap();
    std::fs::write(
        w.api.join(".awman/Dockerfile.pi"),
        "FROM awman-api:latest\nRUN true\n",
    )
    .unwrap();
    let settings = w.api.join(".awman/config.json");
    std::fs::write(
        &settings,
        r#"{"workflows":{"dynamic":{"agentsToModels":{"pi":["model"]}}}}"#,
    )
    .unwrap();
    let tab = w.tab(record.metadata.id, None, None);
    w.git()
        .commit_all_logged(
            &w.api,
            "dynamic pool",
            &mut awman::data::message::RecordingMessageSink::default(),
        )
        .unwrap();
    let session = shared(tab);
    // Hold the first real agent invocation; image environment probes remain
    // immediate. The fixture writes exactly what the leader would generate,
    // at the host directory the production mount grants that leader.
    w.docker.on(&["run"]).read_stdin().hold_until_released();
    w.docker
        .on(&["run", "--rm", "--network", "none"])
        .stdout("HOME=/home/awman\n");
    let docker = w.docker.clone();
    let feed = async move {
        tokio::task::spawn_blocking(move || {
            let call = docker.wait_until_held(std::time::Duration::from_secs(20));
            let mount = call.argv.windows(2).filter(|p| p[0] == "-v").map(|p| &p[1])
                .find_map(|m| m.strip_suffix(":/awman/context/workflow").or_else(|| m.strip_suffix(":/awman/context/workflow:rw")))
                .expect("leader workflow context mount");
            std::fs::write(Path::new(mount).join("workflow.toml"), "agent='pi'\n[[step]]\nname='generated'\nprompt='GENERATED_TASK_SENTINEL'\nrepo='web'\nrepos=['web']\n").unwrap();
            docker.release();
        }).await.unwrap();
    };
    let (outcome, ()) = tokio::join!(
        run(
            &w,
            &session,
            "exec workflow",
            &["--dynamic", "--leader", "pi::model", "--work-item", "1"]
        ),
        feed
    );
    outcome.ran.succeeded();
    assert_eq!(outcome.agents.len(), 2, "{}", outcome.ran.output);
    let leader = &outcome.agents[0];
    assert_eq!(leader.prompt.matches(CONTEXT_HEADING).count(), 1);
    assert!(leader.prompt.contains("/workspace/repos/api"));
    assert!(leader.prompt.contains("/workspace/repos/web"));
    assert_ne!(
        leader.launch.host("/workspace/repos/api"),
        w.api,
        "dynamic leader uses the actual worktree"
    );
    let step = &outcome.agents[1];
    assert_eq!(step.launch.cwd, "/workspace/repos/web");
    assert!(!step.launch.mounts.contains_key("/workspace/repos/api"));
    assert_eq!(step.prompt.matches(CONTEXT_HEADING).count(), 1);
    assert!(step
        .prompt
        .trim_end()
        .ends_with("\n---\nGENERATED_TASK_SENTINEL"));
    assert_eq!(
        leader.launch.host("/workspace/repos/web"),
        step.launch.host("/workspace/repos/web")
    );
}

#[tokio::test]
async fn explicit_project_opt_out_wins_over_unknown_skill_discovery() {
    let w = world("command::project::custom_agents::routes::explicit_project_opt_out_wins_over_unknown_skill_discovery");
    let record = w.create("Disabled with skills", SetupSource::PrimaryRepo);
    let path = define(&w, &w.api, &format!("{PI}[workspace]\nprojects = false\n"));
    let native = w.web.join(".agents/skills/competing");
    std::fs::create_dir_all(&native).unwrap();
    std::fs::write(
        native.join("SKILL.md"),
        "---\nname: competing\ndescription: competitor\n---\n",
    )
    .unwrap();
    let session = shared(w.tab(record.metadata.id, None, None));
    let outcome = run(&w, &session, "exec prompt", &["--agent", "pi", "inspect"]).await;
    disabled_refusal(&outcome, &path, "explicit opt-out precedes skill preflight");
}

#[tokio::test(flavor = "multi_thread")]
async fn parsed_cli_custom_project_commands_deliver_text_and_work_item_input() {
    let w = world("command::project::custom_agents::routes::parsed_cli_custom_project_commands_deliver_text_and_work_item_input");
    let record = w.create("Pi CLI", SetupSource::PrimaryRepo);
    define(&w, &w.api, PI);
    let items = w.api.join("aspec/work-items");
    std::fs::create_dir_all(&items).unwrap();
    std::fs::write(items.join("0001-cli.md"), "# CLI task\nCLI_ITEM_SENTINEL\n").unwrap();
    let host_agent = w.s.install_fake(crate::support::fake_cli_exe(), "pi");
    let id = record.metadata.id.to_string();
    for args in [
        vec!["chat", "--headless", "--project", &id, "--agent", "pi"],
        vec![
            "exec",
            "prompt",
            "--headless",
            "--project",
            &id,
            "--agent",
            "pi",
            "CLI_TEXT_SENTINEL",
        ],
        vec![
            "exec",
            "prompt",
            "--headless",
            "--project",
            &id,
            "--agent",
            "pi",
            "--work-item",
            "1",
        ],
    ] {
        let mark = w.docker.calls().len();
        let output = crate::support::awman(&w.s)
            .current_dir(&w.api)
            .args(&args)
            .run();
        output.assert_success();
        let calls = w.docker.calls();
        let agent = calls
            .iter()
            .skip(mark)
            .find(|c| {
                c.argv.first().is_some_and(|v| v == "run") && c.argv.iter().any(|v| v == "pi")
            })
            .unwrap();
        let prompt = String::from_utf8_lossy(&agent.stdin);
        assert_eq!(
            prompt.matches(CONTEXT_HEADING).count(),
            1,
            "{args:?}: {prompt}"
        );
        assert!(prompt.contains("/workspace/repos/web"));
        if args.contains(&"--work-item") {
            assert!(prompt.contains("CLI_ITEM_SENTINEL"));
        }
        if args.contains(&"CLI_TEXT_SENTINEL") {
            assert!(
                prompt.ends_with("CLI_TEXT_SENTINEL\n") || prompt.ends_with("CLI_TEXT_SENTINEL")
            );
        }
    }
    assert!(
        host_agent.calls().is_empty(),
        "the synthetic CLI never executes on the host"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn instance_frontend_delivers_the_same_custom_context_and_refuses_opt_out() {
    use awman::command::dispatch::{
        catalogue::{CommandCatalogue, FrontendKind},
        parsed_input, Dispatch, Engines,
    };
    use awman::command::instance::{
        feeds::TabCommandFeeds,
        frontend::{DialogChannels, InstanceCommandFrontend},
    };
    use awman::engine::agent_runtime::frontend::AgentIo;
    let w = world("command::project::custom_agents::routes::instance_frontend_delivers_the_same_custom_context_and_refuses_opt_out");
    let record = w.create("Pi instance", SetupSource::PrimaryRepo);
    for enabled in [true, false] {
        define(
            &w,
            &w.api,
            &format!(
                "{PI}{}",
                if enabled {
                    ""
                } else {
                    "[workspace]\nprojects=false\n"
                }
            ),
        );
        let session = shared(w.tab(record.metadata.id, None, None));
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        drop(response_tx); // Unexpected questions fail immediately.
        let (stdout, _output) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let front = InstanceCommandFrontend::new(
            parsed_input::parse(
                "exec prompt --agent pi --headless INSTANCE_TASK_SENTINEL",
                CommandCatalogue::get(),
            )
            .unwrap(),
            DialogChannels::new(request_tx, response_rx),
            AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        )
        .with_kind(FrontendKind::RELAYED_CLI);
        let mark = w.docker.calls().len();
        let outcome = Dispatch::new(front, session, Engines::for_env(w.env.clone()).unwrap())
            .run_command(&["exec", "prompt"])
            .await;
        assert!(
            request_rx.try_recv().is_err(),
            "launch needs no extra questions"
        );
        let calls = w.docker.calls();
        let launches: Vec<_> = calls
            .iter()
            .skip(mark)
            .filter(|c| {
                c.argv.first().is_some_and(|v| v == "run") && c.argv.iter().any(|v| v == "pi")
            })
            .collect();
        if enabled {
            assert!(outcome.is_ok(), "{outcome:?}");
            assert_eq!(launches.len(), 1);
            let prompt = String::from_utf8_lossy(&launches[0].stdin);
            assert_eq!(prompt.matches(CONTEXT_HEADING).count(), 1, "{prompt}");
            assert!(prompt.contains("INSTANCE_TASK_SENTINEL"));
            assert!(prompt.contains("/workspace/repos/web"));
        } else {
            assert_eq!(outcome.unwrap_err().code(), "agent_projects_disabled");
            assert!(launches.is_empty());
        }
    }
}

#[tokio::test]
async fn unsupported_custom_automation_and_profile_routes_refuse_before_preparation() {
    let w = world("command::project::custom_agents::routes::unsupported_custom_automation_and_profile_routes_refuse_before_preparation");
    let record = w.create("Pi unsupported transports", SetupSource::PrimaryRepo);
    define(&w, &w.api, PI);
    let session = shared(w.tab(record.metadata.id, None, None));
    for extra in [
        vec!["--automation=auto", "--settings-profile", "private"],
        vec!["--settings-profile", "private"],
    ] {
        let mut args = vec!["--agent", "pi", "--headless"];
        args.extend(extra);
        args.push("task");
        let outcome = run(&w, &session, "exec prompt", &args).await;
        let error = outcome.ran.result.unwrap_err();
        assert_eq!(error.code(), "native_capability_unavailable", "{error}");
        assert!(outcome.ran.launches.is_empty());
        assert!(outcome.ran.builds.is_empty());
        assert!(outcome
            .verbs
            .iter()
            .all(|v| !["run", "build", "image", "create"].contains(&v.as_str())));
    }
}

#[cfg(unix)] // `ready` refuses a named project on Windows, where projects are unsupported
#[tokio::test(flavor = "multi_thread")]
async fn ready_refresh_uses_the_custom_project_audit_and_prepare_only_starts_no_agent() {
    let w = world("command::project::custom_agents::routes::ready_refresh_uses_the_custom_project_audit_and_prepare_only_starts_no_agent");
    let record = w.create("Pi ready", SetupSource::Project);
    define(&w, &record.dir, PI);
    let session = shared(w.tab(record.metadata.id, None, None));
    let prepared = run(
        &w,
        &session,
        "ready",
        &["--agent", "pi", "--prepare-only", "--build"],
    )
    .await;
    prepared.ran.succeeded();
    assert!(prepared.agents.is_empty());
    let audit = run(&w, &session, "ready", &["--agent", "pi", "--refresh"]).await;
    audit.ran.succeeded();
    assert_eq!(audit.agents.len(), 1, "{}", audit.ran.output);
    let agent = &audit.agents[0];
    assert!(agent.launch.read_only("/workspace/repos/api"));
    assert!(agent.launch.read_only("/workspace/repos/web"));
    assert!(!agent.launch.read_only("/awman/project"));
    assert!(
        agent.prompt.starts_with(CONTEXT_HEADING),
        "{}",
        agent.prompt
    );
    assert_eq!(agent.prompt.matches(CONTEXT_HEADING).count(), 1);
    assert!(agent.prompt.contains("/awman/project/Dockerfile.dev"));
    let init = run(&w, &session, "init", &["--agent", "pi"]).await;
    init.ran.succeeded();
    assert!(
        init.agents.is_empty(),
        "unattended init requires explicit audit consent"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_custom_leader_and_offered_pool_opt_out_refuse_before_worktrees_or_images() {
    let w = world("command::project::custom_agents::routes::dynamic_custom_leader_and_offered_pool_opt_out_refuse_before_worktrees_or_images");
    let record = w.create("Pi dynamic refusal", SetupSource::PrimaryRepo);
    let definition = define(
        &w,
        &w.api,
        &format!("{PI}[modes]\nyolo=['--yolo']\n[workspace]\nprojects=false\n"),
    );
    let items = w.api.join("aspec/work-items");
    std::fs::create_dir_all(&items).unwrap();
    std::fs::write(items.join("0001-task.md"), "# Task\nDo something\n").unwrap();
    std::fs::write(
        w.api.join(".awman/Dockerfile.pi"),
        "FROM awman-api:latest\nRUN true\n",
    )
    .unwrap();
    let settings = w.api.join(".awman/config.json");
    std::fs::write(
        &settings,
        r#"{"workflows":{"dynamic":{"agentsToModels":{"pi":["model"]}}}}"#,
    )
    .unwrap();
    let tab = w.tab(record.metadata.id, None, None);
    let session = shared(tab);
    let before = (
        w.git().list_worktrees(&w.api).unwrap().len(),
        w.git().list_worktrees(&w.web).unwrap().len(),
    );
    for leader in ["pi::model", "codex::gpt-5"] {
        let outcome = run(
            &w,
            &session,
            "exec workflow",
            &["--dynamic", "--leader", leader, "--work-item", "1"],
        )
        .await;
        disabled_refusal(&outcome, &definition, leader);
    }
    assert_eq!(
        (
            w.git().list_worktrees(&w.api).unwrap().len(),
            w.git().list_worktrees(&w.web).unwrap().len()
        ),
        before
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn merge_repair_uses_the_last_custom_agent_and_projects_keep_the_unsupported_boundary() {
    // Named projects (and their worktrees) are unsupported on Windows; the
    // default-session repair still runs there.
    let cases: &[bool] = if cfg!(unix) { &[false, true] } else { &[false] };
    for &named in cases {
        let w = world("command::project::custom_agents::routes::merge_repair_uses_the_last_custom_agent_and_projects_keep_the_unsupported_boundary");
        define(&w, &w.api, PI);
        for root in [&w.api, &w.web] {
            // The real repository ignores runtime checkpoints. The fixture
            // must do so too: an external edit must not sweep a live atomic
            // checkpoint sibling into `git add -A` while it is renamed.
            std::fs::write(root.join(".gitignore"), ".awman/workflows/\n").unwrap();
            let checkpoint = root.join(".awman/workflows/.tmp-fixture-checkpoint");
            std::fs::create_dir_all(checkpoint.parent().unwrap()).unwrap();
            std::fs::write(&checkpoint, "runtime only\n").unwrap();
            w.git()
                .commit_all_logged(
                    root,
                    "fixture markers and definition",
                    &mut awman::data::message::RecordingMessageSink::default(),
                )
                .unwrap();
            let tracked =
                w.s.command("git")
                    .args(["ls-files", "--", ".awman/workflows/.tmp-fixture-checkpoint"])
                    .current_dir(root)
                    .run();
            tracked.assert_success();
            assert!(tracked.stdout_text().is_empty());
            assert!(checkpoint.exists(), "ignored runtime state stays present");
        }
        let session = if named {
            let record = w.create("Pi merge boundary", SetupSource::PrimaryRepo);
            shared(w.tab(record.metadata.id, None, None))
        } else {
            shared(w.default_session(&w.api))
        };
        let workflow = w.s.work().join("merge.toml");
        std::fs::write(
            &workflow,
            "agent='pi'\n[[step]]\nname='last-custom'\nprompt='change the source'\n",
        )
        .unwrap();
        w.docker.on(&["run"]).read_stdin().hold_until_released();
        w.docker
            .on(&["run", "--rm", "--network", "none"])
            .stdout("HOME=/home/awman\n");
        let docker = w.docker.clone();
        let git = w.git();
        let original = w.api.clone();
        let feed = async move {
            tokio::task::spawn_blocking(move || {
                let _release = ReleaseHeldFake(docker.clone());
                let call = docker.wait_until_held(std::time::Duration::from_secs(20));
                let guest = if named {
                    ":/workspace/repos/api"
                } else {
                    ":/workspace"
                };
                let checkout = call
                    .argv
                    .windows(2)
                    .filter(|p| p[0] == "-v")
                    .find_map(|p| {
                        p[1].strip_suffix(guest)
                            .or_else(|| p[1].strip_suffix(&format!("{guest}:rw")))
                    })
                    .map(PathBuf::from)
                    .expect("primary worktree mount");
                assert_ne!(checkout, original);
                for (root, body) in [
                    (&checkout, "workflow change\n"),
                    (&original, "concurrent target change\n"),
                ] {
                    std::fs::write(root.join("src/lib.rs"), body).unwrap();
                    git.commit_all_logged(
                        root,
                        "divergent edit",
                        &mut awman::data::message::RecordingMessageSink::default(),
                    )
                    .unwrap();
                }
            })
            .await
            .unwrap();
        };
        let args = [
            workflow.to_str().unwrap(),
            "--headless",
            "--worktree",
            "--on-merge-failure",
            "agent",
        ];
        let (outcome, ()) = tokio::join!(run(&w, &session, "exec workflow", &args), feed);
        assert_eq!(
            outcome.agents.len(),
            if named { 1 } else { 2 },
            "named={named}: {:?}\n{}",
            outcome.ran.result,
            outcome.ran.output
        );
        if named {
            assert!(
                outcome
                    .ran
                    .output
                    .contains("merge-fix agent is not available in a project"),
                "{}",
                outcome.ran.output
            );
        } else {
            let repair = &outcome.agents[1];
            assert_eq!(repair.launch.host("/workspace"), w.api);
            assert!(
                repair.prompt.contains("merge") || repair.prompt.contains("conflict"),
                "{}",
                repair.prompt
            );
        }
    }
}
