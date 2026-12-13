//! Publication mechanics and durable workflow outcomes, without external services.
use awman::data::{
    message::{UserMessage, UserMessageSink},
    project::{publication::*, RepoBindingId},
    session::{Session, SessionOpenOptions},
    workflow_definition::{TeardownStep, Workflow, WorkflowFormat, WorkflowStep},
    workflow_state::{PhaseKind, WorkflowState},
};
use awman::engine::{
    agent_runtime::{
        background::{AgentExec, ExecOutput},
        execution::AgentExecution,
    },
    error::EngineError,
    git::GitEngine,
    workflow::{
        actions::*,
        factory::{AgentExecutionFactory, WorkflowRuntimeContext},
        frontend::WorkflowFrontend,
        step_commands::StepCommandOptions,
        WorkflowEngine, WorkflowEngineDeps, WorkflowSpec,
    },
};
use awman_test_support::{capability::LocalGit, fixtures::RepoBuilder, TestSandbox};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

struct Shell {
    sandbox: Arc<TestSandbox>,
    cwd: PathBuf,
}
impl AgentExec for Shell {
    fn exec(
        &self,
        command: &str,
        env: Option<&HashMap<String, String>>,
    ) -> Result<ExecOutput, EngineError> {
        let mut cmd = self
            .sandbox
            .command("sh")
            .args(["-c", command])
            .current_dir(&self.cwd);
        if let Some(env) = env {
            for (key, value) in env {
                cmd = cmd.env(key, value);
            }
        }
        let output = cmd.run();
        Ok(ExecOutput {
            stdout: output.stdout_text(),
            stderr: output.stderr_text(),
            exit_code: if output.exit.success() { 0 } else { 1 },
        })
    }
}
struct NoAgents;
#[async_trait::async_trait]
impl AgentExecutionFactory for NoAgents {
    async fn stop_agent(
        &self,
        _: &awman::data::session::AgentHandle,
        _: Option<awman::engine::agent_runtime::execution::CancelHandle>,
    ) -> Result<(), EngineError> {
        Ok(())
    }
    async fn execution_for_step(
        &self,
        _: &WorkflowStep,
        _: &Session,
        _: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        panic!("publication never launches an agent")
    }
    fn inject_prompt(&self, _: &AgentExecution, _: &str) -> Result<Option<()>, EngineError> {
        Ok(None)
    }
}
struct Frontend;
impl UserMessageSink for Frontend {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}
impl WorkflowFrontend for Frontend {
    fn confirm_resume(&mut self, _: &ResumeMismatch) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn show_workflow_control_board(
        &mut self,
        _: &WorkflowState,
        _: &AvailableActions,
    ) -> Result<NextAction, EngineError> {
        Ok(NextAction::Abort)
    }
    fn yolo_countdown_tick(
        &mut self,
        _: &str,
        _: Duration,
        _: Duration,
    ) -> Result<YoloTickOutcome, EngineError> {
        Ok(YoloTickOutcome::Cancel)
    }
    fn report_step_status(&mut self, _: &WorkflowStep, _: WorkflowStepStatus) {}
    fn report_workflow_completed(&mut self, _: &WorkflowOutcome) {}
}
fn deps() -> WorkflowEngineDeps {
    WorkflowEngineDeps {
        frontend: Box::new(Frontend),
        agent_factory: Box::new(NoAgents),
    }
}
fn workflow() -> Workflow {
    Workflow::parse("title='secondary-test'\n[[step]]\nname='change'\nprompt='change'\n[[teardown]]\ntype='push_branch'\nrepo='web'",WorkflowFormat::Toml).unwrap()
}

#[test]
fn push_retry_checks_same_head_and_pr_retry_reuses_existing_request() {
    let s = Arc::new(crate::support::sandbox(
        "engine::project::publication::push_retry_checks_same_head_and_pr_retry_reuses_existing_request",
    ));
    s.require::<LocalGit>();
    let source = RepoBuilder::new(&s, "source")
        .branch("feature")
        .file("file", "change")
        .init();
    let primary = s.work().join("primary.git");
    let secondary = s.work().join("secondary.git");
    for remote in [&primary, &secondary] {
        s.command("git")
            .args(["init", "--bare"])
            .arg(remote)
            .run()
            .assert_success();
    }
    let git = GitEngine::with_env(crate::support::env_snapshot(&s));
    let head = git.head_sha(source.path()).unwrap();
    let shell = Shell {
        sandbox: s.clone(),
        cwd: source.path().to_owned(),
    };
    let opts = StepCommandOptions {
        remote_url: Some(secondary.display().to_string()),
        ..Default::default()
    };
    let push = TeardownStep::PushBranch {
        remote: None,
        branch: Some("feature".into()),
    };
    let first = GitEngine::publish_in_container(&shell, &push, &opts, "feature", &head).unwrap();
    assert!(first.is_published());
    assert_eq!(
        GitEngine::publish_in_container(&shell, &push, &opts, "feature", &head).unwrap(),
        first
    );
    let actual = s
        .command("git")
        .args(["ls-remote", "--heads"])
        .arg(&secondary)
        .run();
    actual.assert_success();
    assert!(actual.stdout_text().contains(&head));
    let untouched = s
        .command("git")
        .args(["ls-remote", "--heads"])
        .arg(&primary)
        .run();
    untouched.assert_success();
    assert!(untouched.stdout.is_empty());
    // The branch was pushed above; the PR's HTTPS destination resolves to it.
    s.command("git")
        .args([
            "config",
            &format!("url.{}.insteadOf", secondary.display()),
            "https://secondary.test/team/web.git",
        ])
        .current_dir(source.path())
        .run()
        .assert_success();
    // An existing *open* PR prevents create on retry (only open PRs are
    // listed; see the next test for closed and merged ones).
    let gh = s.install_fake(crate::support::fake_cli_exe(), "gh");
    gh.on(&["pr", "list"])
        .stdout("https://secondary.test/team/web/pull/42\n");
    let pr = TeardownStep::CreatePullRequest {
        title: None,
        body: None,
        base: Some("main".into()),
    };
    let pr_opts = StepCommandOptions {
        remote_url: Some("https://secondary.test/team/web.git".into()),
        ..Default::default()
    };
    for _ in 0..2 {
        let status =
            GitEngine::publish_in_container(&shell, &pr, &pr_opts, "feature", &head).unwrap();
        assert!(matches!(
            status,
            PublicationStatus::PullRequest { created: false, .. }
        ));
    }
    assert_eq!(gh.calls().len(), 2);
    assert!(gh
        .calls()
        .iter()
        .all(|c| c.argv.starts_with(&["pr".into(), "list".into()])));
    std::fs::write(source.path().join("file"), "dirty retained work").unwrap();
    let error =
        GitEngine::publish_in_container(&shell, &push, &opts, "feature", &head).unwrap_err();
    assert!(error
        .to_string()
        .contains(PublicationDenial::DirtyCheckout.code()));
    drop(shell);
    drop(source);
    Arc::try_unwrap(s)
        .expect("all owned processes ended")
        .finish();
}

#[tokio::test]
async fn denied_resume_overwrites_saved_success_and_reports_retained_checkout() {
    let s = crate::support::sandbox(
        "engine::project::publication::denied_resume_overwrites_saved_success_and_reports_retained_checkout",
    );
    let session = Session::open_at_directory_root(
        s.work(),
        SessionOpenOptions {
            env: Some(crate::support::env_snapshot(&s)),
            ..Default::default()
        },
    )
    .unwrap();
    let workflow = workflow();
    let binding = RepoBindingId::new();
    let targets = vec![(
        0,
        RepoPublicationOutcome {
            binding,
            slug: "web".into(),
            status: PublicationStatus::NotRequested,
            retained_checkout: Some(s.work().join("kept-web").display().to_string()),
            last_published: None,
        },
    )];
    let steps: Vec<_> = workflow.teardown.iter().map(|e| e.step.clone()).collect();
    let mut engine =
        WorkflowEngine::new(&session, WorkflowSpec::new(workflow.clone()), deps()).unwrap();
    engine.bind_publications(&targets).unwrap();
    struct Success;
    impl AgentExec for Success {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            Ok(ExecOutput {
                stdout: serde_json::to_string(&PublicationStatus::Pushed {
                    branch: "feature".into(),
                    head: "0123456789".into(),
                })
                .unwrap(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }
    engine
        .run_phase(PhaseKind::Teardown, &steps, &[false], &[], |_| {
            Ok(Box::new(Success))
        })
        .unwrap();
    assert!(engine.state().publications[0].status.is_published());
    assert!(!engine.state().needs_publication_retry());
    drop(engine);
    let mut resumed = WorkflowEngine::resume(&session, WorkflowSpec::new(workflow), deps())
        .await
        .unwrap();
    assert!(resumed.state().publications[0].status.is_published());
    resumed.bind_publications(&targets).unwrap();
    let result = resumed
        .run_phase(PhaseKind::Teardown, &steps, &[false], &[], |_| {
            Err(EngineError::Config(
                PublicationDenial::NoGrant.code().into(),
            ))
        })
        .unwrap();
    assert!(!result.any_failed && result.secondary_publication_failed);
    assert!(resumed.state().needs_publication_retry());
    let mut cancelled = resumed.state().clone();
    cancelled.cancelled_at = Some(cancelled.updated_at);
    assert!(!cancelled.needs_publication_retry());
    assert_eq!(
        resumed.state().publications[0].status,
        PublicationStatus::Denied {
            reason: PublicationDenial::NoGrant
        }
    );
    assert!(resumed.state().publications[0]
        .retained_checkout
        .as_ref()
        .unwrap()
        .ends_with("kept-web"));
    // The earlier successful push is kept beside the denial.
    assert!(resumed.state().publications[0]
        .last_published
        .as_ref()
        .is_some_and(|s| s.is_published()));
    for reason in [
        PublicationDenial::NoRemote,
        PublicationDenial::RemoteMismatch,
        PublicationDenial::DirtyCheckout,
        PublicationDenial::CredentialUnavailable,
        PublicationDenial::OperationNotGranted,
    ] {
        let result = resumed
            .run_phase(PhaseKind::Teardown, &steps, &[false], &[], |_| {
                Err(EngineError::Config(reason.code().into()))
            })
            .unwrap();
        assert!(!result.any_failed && result.secondary_publication_failed);
        assert_eq!(
            resumed.state().publications[0].status,
            PublicationStatus::Denied { reason }
        );
        assert!(resumed.state().publications[0].retained_checkout.is_some());
    }
    let mut changed = targets.clone();
    changed[0].1.binding = RepoBindingId::new();
    assert!(resumed.bind_publications(&changed).is_err());
    drop(resumed);
    s.finish();
}

#[cfg(unix)]
#[test]
fn secondary_helper_answers_only_its_remote_with_its_separate_token() {
    use awman::engine::workflow::step_commands::{transport_git, PushAuth};
    let s = Arc::new(crate::support::sandbox(
        "engine::project::publication::secondary_helper_answers_only_its_remote_with_its_separate_token",
    ));
    s.require::<LocalGit>();
    let source = RepoBuilder::new(&s, "helper").file("file", "change").init();
    let shell = Shell {
        sandbox: s.clone(),
        cwd: source.path().to_owned(),
    };
    let secondary_token = "test-secret-secondary-helper";
    let primary_token = "test-secret-primary-helper";
    s.redact(secondary_token);
    s.redact(primary_token);
    use awman::command::project::publication::PublicationAdmission;
    use awman::data::fs::auth_paths::AuthPathResolver;
    use awman::data::{
        secret::SecretString,
        workflow_prerequisites::{GitRemoteUrl, PrerequisiteStepKind},
    };
    use awman::engine::overlay::{prerequisite_grants::GrantTarget, OverlayEngine};
    use awman::engine::workflow::prerequisite_grants::PrerequisiteGrants;
    let remote = GitRemoteUrl::parse("https://secondary.test/team/web.git");
    let binding = RepoBindingId::new();
    let decisions = [SecondaryPublicationGrant {
        binding,
        remote: remote.redacted.clone(),
        operations: vec![PublicationOperation::Push],
        credential: PublicationCredentialRef::TokenEnv {
            name: "WEB_PUBLISH_TOKEN".into(),
        },
    }];
    let token = PublicationAdmission::new(&decisions)
        .token_grant(
            binding,
            &remote,
            PublicationOperation::Push,
            &[SecretString::new(primary_token)],
            |name| {
                assert_eq!(name, "WEB_PUBLISH_TOKEN");
                Some(SecretString::new(secondary_token))
            },
        )
        .unwrap();
    let git = GitEngine::with_env(crate::support::env_snapshot(&s));
    let pinned = git.capture_workflow_git_source(source.path()).unwrap();
    let overlays = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()))
        .prerequisite_grant_overlays(
            &GrantTarget {
                repo: Some(source.path()),
                git_source: Some(&pinned),
                step_kind: PrerequisiteStepKind::PushBranch,
                phase: PhaseKind::Teardown,
                container_home: Some("/root"),
                remote: Some(&remote),
                session_git_socket: None,
            },
            &PrerequisiteGrants {
                token: Some(token),
                token_destinations: [remote.redacted.clone()].into_iter().collect(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(overlays.secret_env.len(), 1);
    assert_eq!(overlays.secret_env[0].1.expose(), secondary_token);
    let opts = StepCommandOptions {
        remote_url: Some(remote.redacted),
        push_auth: overlays.push_auth.clone(),
    };
    assert!(matches!(opts.push_auth, PushAuth::HttpsToken { .. }));
    let mut env: HashMap<_, _> = overlays.env_literals.iter().cloned().collect();
    env.extend(
        overlays
            .secret_env
            .iter()
            .map(|(key, value)| (key.clone(), value.expose().to_string())),
    );
    let command = format!(
        "printf 'protocol=https\\nhost=secondary.test\\npath=team/web.git\\n\\n' | {} credential fill",
        transport_git(&opts)
    );
    let reply = shell.exec(&command, Some(&env)).unwrap();
    assert_eq!(reply.exit_code, 0);
    assert!(reply.stdout.contains(secondary_token));
    assert!(!reply.stdout.contains(primary_token));
    let wrong = shell
        .exec(
            &command.replace("host=secondary.test", "host=primary.test"),
            Some(&env),
        )
        .unwrap();
    assert_ne!(wrong.exit_code, 0);
    assert!(!wrong.stdout.contains(secondary_token));
    drop(shell);
    drop(source);
    Arc::try_unwrap(s).unwrap().finish();
}

#[test]
fn pr_creation_returns_a_recorded_url_and_lookup_failure_never_creates() {
    let s = Arc::new(crate::support::sandbox(
        "engine::project::publication::pr_creation_returns_a_recorded_url_and_lookup_failure_never_creates",
    ));
    s.require::<LocalGit>();
    let source = RepoBuilder::new(&s, "pr-source")
        .file("file", "change")
        .init();
    let git = GitEngine::with_env(crate::support::env_snapshot(&s));
    let branch = git.current_branch(source.path()).unwrap();
    let head = git.head_sha(source.path()).unwrap();
    let shell = Shell {
        sandbox: s.clone(),
        cwd: source.path().to_owned(),
    };
    let gh = s.install_fake(crate::support::fake_cli_exe(), "gh");
    gh.on(&["pr", "list"]).stdout("");
    gh.on(&["pr", "create"])
        .stdout("https://secondary.test/team/web/pull/43\n");
    let pr = TeardownStep::CreatePullRequest {
        title: Some("Web changes".into()),
        body: None,
        base: None,
    };
    let opts = StepCommandOptions {
        remote_url: Some("https://secondary.test/team/web.git".into()),
        ..Default::default()
    };
    publish_branch_for(
        &s,
        source.path(),
        "https://secondary.test/team/web.git",
        &branch,
    );
    let created = GitEngine::publish_in_container(&shell, &pr, &opts, &branch, &head).unwrap();
    assert!(matches!(
        created,
        PublicationStatus::PullRequest { created: true, .. }
    ));
    assert_eq!(gh.calls().len(), 2);
    // Replacement scenario: gh's query is now denied. No blind create follows.
    gh.on(&["pr", "list"]).exit(1);
    assert!(GitEngine::publish_in_container(&shell, &pr, &opts, &branch, &head).is_err());
    assert_eq!(
        gh.calls()
            .iter()
            .filter(|c| c.argv.starts_with(&["pr".into(), "create".into()]))
            .count(),
        1
    );
    drop(shell);
    drop(source);
    Arc::try_unwrap(s).unwrap().finish();
}

/// Review finding M2: a merged or closed pull request for the branch is not
/// "already published". Only open ones are listed, so a new PR is created,
/// and gh is pinned to the granted repository (never inferred from the
/// container's cwd or another binding's remotes).
#[test]
fn a_closed_or_merged_pr_is_not_reused_and_gh_targets_the_granted_repository() {
    let s = Arc::new(crate::support::sandbox(
        "engine::project::publication::a_closed_or_merged_pr_is_not_reused_and_gh_targets_the_granted_repository",
    ));
    s.require::<LocalGit>();
    let source = RepoBuilder::new(&s, "pr-source")
        .file("file", "change")
        .init();
    let git = GitEngine::with_env(crate::support::env_snapshot(&s));
    let branch = git.current_branch(source.path()).unwrap();
    let head = git.head_sha(source.path()).unwrap();
    let shell = Shell {
        sandbox: s.clone(),
        cwd: source.path().to_owned(),
    };
    let gh = s.install_fake(crate::support::fake_cli_exe(), "gh");
    // With `--state open`, gh lists nothing for a branch whose only PR was
    // merged or closed.
    gh.on(&["pr", "list"]).stdout("");
    gh.on(&["pr", "create"])
        .stdout("https://secondary.test/team/web/pull/44\n");
    let pr = TeardownStep::CreatePullRequest {
        title: Some("Web changes".into()),
        body: None,
        base: None,
    };
    let opts = StepCommandOptions {
        remote_url: Some("https://secondary.test/team/web.git".into()),
        ..Default::default()
    };
    publish_branch_for(
        &s,
        source.path(),
        "https://secondary.test/team/web.git",
        &branch,
    );
    let created = GitEngine::publish_in_container(&shell, &pr, &opts, &branch, &head).unwrap();
    assert!(matches!(
        created,
        PublicationStatus::PullRequest { created: true, .. }
    ));
    let calls = gh.calls();
    let list = calls
        .iter()
        .find(|c| c.argv.starts_with(&["pr".into(), "list".into()]))
        .unwrap();
    let flag = |c: &awman_test_support::fakes::Call, name: &str| {
        c.argv
            .iter()
            .position(|a| a == name)
            .and_then(|i| c.argv.get(i + 1).cloned())
    };
    assert_eq!(flag(list, "--state").as_deref(), Some("open"));
    assert_eq!(
        flag(list, "--repo").as_deref(),
        Some("secondary.test/team/web")
    );
    for call in &calls {
        assert_eq!(
            call.env.get("GH_REPO").map(String::as_str),
            Some("secondary.test/team/web"),
            "{:?}",
            call.argv
        );
    }
    // A destination gh cannot be pinned to is refused before any gh call.
    let before = gh.calls().len();
    let local = StepCommandOptions {
        remote_url: Some("/srv/secondary.git".into()),
        ..Default::default()
    };
    assert!(GitEngine::publish_in_container(&shell, &pr, &local, &branch, &head).is_err());
    assert_eq!(gh.calls().len(), before);
    drop(shell);
    drop(source);
    Arc::try_unwrap(s).unwrap().finish();
}

/// Make `url` resolve to a local bare repository holding `branch` at the
/// checkout's HEAD, as if an earlier push_branch step had published it.
fn publish_branch_for(s: &TestSandbox, checkout: &Path, url: &str, branch: &str) -> PathBuf {
    let bare = s
        .work()
        .join(format!("remote-{}.git", uuid::Uuid::new_v4()));
    s.command("git")
        .args(["init", "-q", "--bare"])
        .arg(&bare)
        .run()
        .assert_success();
    s.command("git")
        .args(["config", &format!("url.{}.insteadOf", bare.display()), url])
        .current_dir(checkout)
        .run()
        .assert_success();
    s.command("git")
        .arg("push")
        .arg("-q")
        .arg(&bare)
        .arg(format!("HEAD:refs/heads/{branch}"))
        .current_dir(checkout)
        .run()
        .assert_success();
    bare
}

#[test]
fn a_pull_request_is_never_reported_for_an_unpushed_head() {
    let s = Arc::new(crate::support::sandbox(
        "engine::project::publication::a_pull_request_is_never_reported_for_an_unpushed_head",
    ));
    s.require::<LocalGit>();
    let source = RepoBuilder::new(&s, "pr-source")
        .file("file", "change")
        .init();
    let git = GitEngine::with_env(crate::support::env_snapshot(&s));
    let branch = git.current_branch(source.path()).unwrap();
    let shell = Shell {
        sandbox: s.clone(),
        cwd: source.path().to_owned(),
    };
    let gh = s.install_fake(crate::support::fake_cli_exe(), "gh");
    gh.on(&["pr", "list"])
        .stdout("https://secondary.test/team/web/pull/45\n");
    let pr = TeardownStep::CreatePullRequest {
        title: None,
        body: None,
        base: None,
    };
    let url = "https://secondary.test/team/web.git";
    let opts = StepCommandOptions {
        remote_url: Some(url.into()),
        ..Default::default()
    };
    let bare = publish_branch_for(&s, source.path(), url, &branch);
    // A commit after the push: the remote branch no longer has HEAD.
    std::fs::write(source.path().join("file"), "later").unwrap();
    for args in [
        vec!["add", "-A"],
        vec![
            "-c",
            "user.name=A",
            "-c",
            "user.email=a@example.test",
            "commit",
            "-q",
            "-m",
            "later",
        ],
    ] {
        s.command("git")
            .args(args)
            .current_dir(source.path())
            .run()
            .assert_success();
    }
    let head = git.head_sha(source.path()).unwrap();
    let error = GitEngine::publish_in_container(&shell, &pr, &opts, &branch, &head).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("secondary_publication_unpushed_head"),
        "{error}"
    );
    assert!(gh.calls().is_empty(), "no pull request lookup or create");
    // Once the new head is pushed, the existing pull request is reported.
    s.command("git")
        .arg("push")
        .arg("-q")
        .arg(&bare)
        .arg(format!("HEAD:refs/heads/{branch}"))
        .current_dir(source.path())
        .run()
        .assert_success();
    assert!(matches!(
        GitEngine::publish_in_container(&shell, &pr, &opts, &branch, &head).unwrap(),
        PublicationStatus::PullRequest { created: false, .. }
    ));
    drop(shell);
    drop(source);
    Arc::try_unwrap(s).unwrap().finish();
}
