//! A Default session's initial review carries its one repository's
//! branch/worktree names (WI 0172) in static and dynamic runs, before any
//! side effect, and cancelling it changes nothing.
use super::*;
use awman::command::{
    dispatch::{catalogue::CommandCatalogue, parsed_input},
    instance::{
        feeds::TabCommandFeeds,
        frontend::{DialogChannels, InstanceCommandFrontend},
    },
};
use awman::data::dialog::{DialogRequest, DialogResponse, ReviewBody};
use awman::engine::agent_runtime::frontend::AgentIo;

#[tokio::test(flavor = "multi_thread")]
async fn default_session_review_names_its_repository_before_any_side_effect() {
    let s = support::sandbox("command::workflow::work_item_execution::naming_review::default_session_review_names_its_repository_before_any_side_effect");
    let session = session(&s, "local", "https://tracker.example/items");
    std::fs::create_dir_all(session.git_root().join(".awman")).unwrap();
    for agent in ["claude", "codex", "opencode"] {
        std::fs::write(
            session
                .git_root()
                .join(format!(".awman/Dockerfile.{agent}")),
            "FROM scratch\n",
        )
        .unwrap();
    }
    let (engines, runtime) = engines(&s, &session);
    let before = engines
        .git_engine
        .checkout_fingerprint(session.git_root())
        .unwrap();
    for dynamic in [false, true] {
        let mut flags = workflow_flags("7", dynamic);
        flags.prerequisites.check_only = false;
        flags.non_interactive = false;
        flags.worktree = true;
        let (requests, requests_rx) = std::sync::mpsc::channel();
        let (responses, responses_rx) = std::sync::mpsc::channel();
        let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let frontend = InstanceCommandFrontend::new(
            parsed_input::parse(
                "exec workflow workflow.toml --worktree",
                CommandCatalogue::get(),
            )
            .unwrap(),
            DialogChannels::new(requests, responses_rx),
            AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        );
        let answerer = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Ok(request) = requests_rx.recv_timeout(std::time::Duration::from_secs(30)) {
                let answer = match &request {
                    DialogRequest::Review(review) => match &review.body {
                        ReviewBody::Prerequisites(report) if report.naming.is_some() => {
                            seen.push(report.naming.clone().unwrap());
                            assert!(review.keys.iter().any(|(k, _)| *k == 'n'));
                            DialogResponse::Char('q')
                        }
                        _ => DialogResponse::Char('\n'),
                    },
                    other => panic!("unexpected dialog before the names review: {other:?}"),
                };
                if responses.send(answer).is_err() {
                    break;
                }
            }
            seen
        });
        let result = ExecWorkflowCommand::new(flags, engines.clone(), session.clone())
            .run_with_frontend(Box::new(frontend))
            .await;
        let seen = answerer.join().unwrap();
        assert!(
            matches!(result, Err(awman::command::error::CommandError::Aborted)),
            "dynamic={dynamic}: {result:?}"
        );
        assert_eq!(seen.len(), 1, "dynamic={dynamic}");
        let naming = &seen[0];
        assert_eq!(naming.rows.len(), 1);
        let row = &naming.rows[0];
        assert!(row.branch.value.starts_with("awman/"), "{row:?}");
        assert!(row.branch.value.contains("0007"), "{row:?}");
        assert!(row.branch.editable && row.worktree.editable);
        assert!(row.destination.ends_with(&row.worktree.value));
        // Nothing was created, recorded or launched.
        assert_eq!(
            engines
                .git_engine
                .list_worktrees(session.git_root())
                .unwrap()
                .len(),
            1,
            "dynamic={dynamic}"
        );
        assert!(
            !awman::data::checkout_allocation::CheckoutAllocationStore::from_env(session.env())
                .unwrap()
                .root()
                .exists()
        );
        assert!(runtime.prompts.lock().unwrap().is_empty());
        assert_eq!(
            engines
                .git_engine
                .checkout_fingerprint(session.git_root())
                .unwrap(),
            before
        );
    }
    s.finish();
}

/// A naming policy that is invalid only in combination (`refs` with the
/// default `/` would produce `refs/…`) refuses a run that plans checkouts,
/// naming the key and its layer before anything is asked or created, and
/// does not refuse a run that names no checkout.
#[tokio::test(flavor = "multi_thread")]
async fn invalid_naming_policy_refuses_only_runs_that_create_checkouts() {
    let s = support::sandbox("command::workflow::work_item_execution::naming_review::invalid_naming_policy_refuses_only_runs_that_create_checkouts");
    let session = session(&s, "local", "https://tracker.example/items");
    std::fs::write(
        session.git_root().join(".awman/config.json"),
        serde_json::to_vec(&json!({
            "workItems": {"source": "local"},
            "worktree": {"naming": {"prefix": "refs"}}
        }))
        .unwrap(),
    )
    .unwrap();
    let session = Session::open_at_git_root(
        session.git_root().to_path_buf(),
        session.git_root().to_path_buf(),
        SessionOpenOptions {
            env: Some(support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let (engines, runtime) = engines(&s, &session);
    for dynamic in [false, true] {
        let run = |worktree: bool| {
            let mut flags = workflow_flags("7", dynamic);
            flags.worktree = worktree;
            let bus = EventBus::new(1024);
            let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
            ExecWorkflowCommand::new(flags, engines.clone(), session.clone())
                .run_with_frontend(Box::new(frontend))
        };
        if !dynamic {
            // No checkout is planned: the naming policy is irrelevant.
            let outcome = run(false).await;
            assert!(outcome.is_ok(), "{outcome:?}");
        }
        let error = run(true).await.unwrap_err().to_string();
        assert!(
            error.contains("worktree.naming.prefix") && error.contains("refs"),
            "dynamic={dynamic}: {error}"
        );
        assert_eq!(
            engines
                .git_engine
                .list_worktrees(session.git_root())
                .unwrap()
                .len(),
            1
        );
    }
    assert!(runtime.prompts.lock().unwrap().is_empty());
    s.finish();
}

/// A check-only run can inspect images, but must not start tool-probe
/// containers or write their cache even when the image is installed.
#[tokio::test(flavor = "multi_thread")]
async fn check_only_does_not_launch_phase_tool_probes() {
    use awman::data::workflow_prerequisites::{PrerequisiteStatus, WorkflowPrerequisite};
    use awman::engine::container::ContainerRuntime;
    let mut s = support::sandbox(
        "command::workflow::work_item_execution::naming_review::check_only_does_not_launch_phase_tool_probes",
    );
    s.env_mut().set("AWMAN_TEST_DOCKER", "1");
    let docker = s.install_fake(support::fake_cli_exe(), "docker");
    awman_test_support::fakes::docker_cli_baseline(&docker);
    docker
        .on(&["run"])
        .stdout("git=1\ngh=1\nssh=1\nuid=1000\nuser=awman\n");
    let session = session(&s, "local", "https://tracker.example/items");
    std::fs::write(
        session.git_root().join("workflow.toml"),
        "[[teardown]]\ntype = 'commit_changes'\nmessage = 'Done'\n[[steps]]\nname = 'run'\nprompt = 'work'\n",
    )
    .unwrap();
    let (mut engines, runtime) = engines(&s, &session);
    engines.container_runtime = Some(Arc::new(ContainerRuntime::docker_in(session.env().clone())));
    for worktree in [false, true] {
        let mut flags = workflow_flags("7", false);
        flags.worktree = worktree;
        let bus = EventBus::new(1024);
        let frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
        let outcome = ExecWorkflowCommand::new(flags, engines.clone(), session.clone())
            .run_with_frontend(Box::new(frontend))
            .await
            .unwrap();
        let report = outcome.prerequisites.unwrap();
        let tool = report.checks.iter().find(|check| matches!(
            &check.prerequisite, WorkflowPrerequisite::ContainerTool { name } if name == "git"
        )).expect("commit_changes requires a Git tool check");
        assert_eq!(tool.status, PrerequisiteStatus::Unknown, "{tool:?}");
        assert!(!docker
            .calls()
            .iter()
            .any(|call| call.argv.first().is_some_and(|arg| arg == "run")));
    }
    assert!(runtime.prompts.lock().unwrap().is_empty());
}

/// Explicit headless input suppresses dialogs even when the command was typed
/// in the TUI, whose frontend ordinarily has interactive capabilities.
#[tokio::test(flavor = "multi_thread")]
async fn headless_tui_check_only_reports_names_without_dialogs() {
    let s = support::sandbox(
        "command::workflow::work_item_execution::naming_review::headless_tui_check_only_reports_names_without_dialogs",
    );
    let session = session(&s, "local", "https://tracker.example/items");
    let (engines, runtime) = engines(&s, &session);
    for dynamic in [false, true] {
        let mut flags = workflow_flags("7", dynamic);
        flags.worktree = true;
        let (requests, requests_rx) = std::sync::mpsc::channel();
        let (responses, responses_rx) = std::sync::mpsc::channel();
        let (stdout, _stdout_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        let command = if dynamic {
            "exec workflow --dynamic --work-item 7 --headless --check-prerequisites"
        } else {
            "exec workflow workflow.toml --worktree --work-item 7 --headless --check-prerequisites"
        };
        let frontend = InstanceCommandFrontend::new(
            parsed_input::parse(command, CommandCatalogue::get()).unwrap(),
            DialogChannels::new(requests, responses_rx),
            AgentIo {
                stdout: stdout.clone(),
                stderr: stdout,
                stdin_tx,
                stdin_rx,
                resize: None,
                initial_size: None,
            },
            TabCommandFeeds::new(),
        );
        let answerer = std::thread::spawn(move || {
            let mut seen = vec![];
            while let Ok(request) = requests_rx.recv_timeout(std::time::Duration::from_secs(30)) {
                seen.push(request);
                if responses.send(DialogResponse::Interrupted).is_err() {
                    break;
                }
            }
            seen
        });
        let result = ExecWorkflowCommand::new(flags, engines.clone(), session.clone())
            .run_with_frontend(Box::new(frontend))
            .await;
        let seen = answerer.join().unwrap();
        assert!(
            seen.is_empty(),
            "dynamic={dynamic}: unexpected dialogs: {seen:?}"
        );
        let outcome = result.unwrap();
        let naming = outcome.prerequisites.unwrap().naming.unwrap();
        assert_eq!(naming.rows.len(), 1);
        assert!(!naming.editable);
    }
    assert!(runtime.prompts.lock().unwrap().is_empty());
}
