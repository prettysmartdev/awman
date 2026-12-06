//! Repository effects through the workflow phase runner and real private Git.
use super::*;
use awman::command::project::publication::repository_summary;
use awman::data::{
    project::{publication::*, RepoBindingId},
    session::Session,
    workflow_definition::{Workflow, WorkflowFormat, WorkflowStep},
    workflow_state::{PhaseKind, PhaseStepStatus, WorkflowState},
};
use awman::engine::{
    agent_runtime::{
        background::{AgentExec, ExecOutput},
        execution::AgentExecution,
    },
    error::EngineError,
    workflow::{
        actions::*,
        factory::{AgentExecutionFactory, WorkflowRuntimeContext},
        frontend::WorkflowFrontend,
        WorkflowEngine, WorkflowEngineDeps, WorkflowSpec,
    },
};
use awman_test_support::TestSandbox;
use std::{collections::HashMap, time::Duration};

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
        let out = cmd.run();
        Ok(ExecOutput {
            stdout: out.stdout_text(),
            stderr: out.stderr_text(),
            exit_code: if out.exit.success() { 0 } else { 1 },
        })
    }
}
struct NoAgents;
#[async_trait::async_trait]
impl AgentExecutionFactory for NoAgents {
    async fn execution_for_step(
        &self,
        _: &WorkflowStep,
        _: &Session,
        _: &WorkflowRuntimeContext,
    ) -> Result<AgentExecution, EngineError> {
        panic!("phase test must not launch agents")
    }
    fn inject_prompt(&self, _: &AgentExecution, _: &str) -> Result<Option<()>, EngineError> {
        Ok(None)
    }
}
#[derive(Default)]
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
fn engine(session: &Session, workflow: &Workflow) -> WorkflowEngine {
    WorkflowEngine::new(
        session,
        WorkflowSpec::new(workflow.clone()),
        WorkflowEngineDeps {
            frontend: Box::new(Frontend),
            agent_factory: Box::new(NoAgents),
        },
    )
    .unwrap()
}
fn workflow(body: &str) -> Workflow {
    Workflow::parse(
        &format!("title='effects'\n[[step]]\nname='agent'\nprompt='change'\n{body}"),
        WorkflowFormat::Toml,
    )
    .unwrap()
}

#[test]
fn commit_changes_stages_only_its_repository_and_preserves_agent_commits() {
    let s = Arc::new(crate::support::sandbox("command::project::worktrees::teardown_effects::commit_changes_stages_only_its_repository_and_preserves_agent_commits"));
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let checkouts = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    for c in &checkouts {
        std::fs::write(c.run_checkout.join("dirty.txt"), "agent work").unwrap();
    }
    let wf = workflow(
        "[[teardown]]\ntype='commit_changes'\nrepo='web'\nmessage='web only'\nadd_all=true\n",
    );
    let steps: Vec<_> = wf.teardown.iter().map(|e| e.step.clone()).collect();
    let mut run = engine(&f.session, &wf);
    // Repository identity is used unless a fixed run identity is supplied.
    s.command("git")
        .args(["config", "user.name", "Web Author"])
        .current_dir(&checkouts[1].run_checkout)
        .run()
        .assert_success();
    s.command("git")
        .args(["config", "user.email", "web@example.test"])
        .current_dir(&checkouts[1].run_checkout)
        .run()
        .assert_success();
    let shell = || Shell {
        sandbox: s.clone(),
        cwd: checkouts[1].run_checkout.clone(),
    };
    assert!(
        !run.run_phase(PhaseKind::Teardown, &steps, &[false], &[], |_| Ok(
            Box::new(shell())
        ))
        .unwrap()
        .any_failed
    );
    assert!(!git.is_clean(&checkouts[0].run_checkout).unwrap());
    assert_eq!(
        git.head_sha(&checkouts[0].run_checkout).unwrap(),
        checkouts[0].base.as_ref().unwrap().as_str()
    );
    assert!(git.is_clean(&checkouts[1].run_checkout).unwrap());
    let author = s
        .command("git")
        .args(["show", "-s", "--format=%an <%ae>"])
        .current_dir(&checkouts[1].run_checkout)
        .run();
    author.assert_success();
    assert_eq!(author.stdout_text().trim(), "Web Author <web@example.test>");
    let committed = git.head_sha(&checkouts[1].run_checkout).unwrap();
    // A clean tree with a commit already made by an agent is still success.
    assert!(
        !run.run_phase(PhaseKind::Teardown, &steps, &[false], &[], |_| Ok(
            Box::new(shell())
        ))
        .unwrap()
        .any_failed
    );
    assert_eq!(git.head_sha(&checkouts[1].run_checkout).unwrap(), committed);
    let out = set.finalize_secondaries(&mut sink);
    assert!(out.removed.is_empty());
    assert!(out.retained[0].ahead && !out.retained[0].dirty);
    let lines = repository_summary(
        &[(checkouts[1].binding, "web".into(), false)],
        &[],
        &out.retained,
        &out.removed,
    );
    assert!(lines[0].text.contains("new commits"));
    assert!(lines[0].text.contains("not merged, pushed or published"));
}

#[test]
fn phase_scripts_clone_and_branch_commands_stay_in_the_selected_checkout() {
    use awman::engine::workflow::step_commands::setup_step_to_shell;
    let s = Arc::new(crate::support::sandbox("command::project::worktrees::teardown_effects::phase_scripts_clone_and_branch_commands_stay_in_the_selected_checkout"));
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    for (i, checkout) in c.iter().enumerate() {
        std::fs::write(
            checkout.run_checkout.join("script.sh"),
            format!("echo {i} > selected.txt\n"),
        )
        .unwrap();
    }
    // Git's URL parser must not interpret a canonical Windows path as an
    // SSH host; use an explicit local transport on every platform.
    let clone_url = reqwest::Url::from_file_path(&c[0].original_root).unwrap();
    let wf = workflow(&format!("[[setup]]\ntype='run_script'\npath='script.sh'\nrepo='web'\n[[setup]]\ntype='clone_repo'\nurl={:?}\ninto='vendor/nested'\nrepo='web'\n[[setup]]\ntype='checkout_create_branch'\nbranch='selected-branch'\nrepo='web'\n", clone_url.as_str()));
    let primary_branch = git.current_branch(&c[0].run_checkout).unwrap();
    let shell = Shell {
        sandbox: s.clone(),
        cwd: c[1].run_checkout.clone(),
    };
    for entry in &wf.setup {
        let (command, env) = setup_step_to_shell(&entry.step);
        let result = shell.exec(&command, env.as_ref()).unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
    }
    assert_eq!(
        std::fs::read_to_string(c[1].run_checkout.join("selected.txt")).unwrap(),
        "1\n"
    );
    assert!(!c[0].run_checkout.join("selected.txt").exists());
    assert!(c[1].run_checkout.join("vendor/nested/.git").is_dir());
    assert!(!c[0].run_checkout.join("vendor").exists());
    assert_eq!(
        git.current_branch(&c[1].run_checkout).as_deref(),
        Some("selected-branch")
    );
    assert_eq!(
        git.current_branch(&c[0].run_checkout).as_deref(),
        Some(primary_branch.as_str())
    );
}

#[test]
fn publication_order_partial_failures_and_cancellation_are_per_binding() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::publication_order_partial_failures_and_cancellation_are_per_binding");
    let f = fixture(&s, false, false);
    let wf = workflow("[[teardown]]\ntype='push_branch'\nrepo='web'\n[teardown.publication]\nremote='https://example.test/team/web.git'\ntoken_env='WEB_PUBLISH_TOKEN'\n[[teardown]]\ntype='push_branch'\n[[teardown]]\ntype='create_pull_request'\nrepo='web'\n[teardown.publication]\nremote='https://example.test/team/web.git'\ntoken_env='WEB_PUBLISH_TOKEN'\n");
    let steps: Vec<_> = wf.teardown.iter().map(|e| e.step.clone()).collect();
    let target = RepoPublicationOutcome {
        binding: f.pin.bindings[1].id,
        slug: "web".into(),
        status: PublicationStatus::NotRequested,
        retained_checkout: Some("/kept/web".into()),
        last_published: None,
    };
    let targets = [(0, target.clone()), (2, target)];
    let mut run = engine(&f.session, &wf);
    run.bind_publications(&targets).unwrap();
    let mut calls = Vec::new();
    struct Success;
    impl AgentExec for Success {
        fn exec(
            &self,
            _: &str,
            _: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            Ok(ExecOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }
    let outcome = run
        .run_phase(PhaseKind::Teardown, &steps, &[false; 3], &[], |r| {
            calls.push(r.index);
            if r.index == 0 {
                Err(EngineError::Config(
                    PublicationDenial::NoGrant.code().into(),
                ))
            } else {
                Ok(Box::new(Success))
            }
        })
        .unwrap();
    // A denied secondary publication is reported per binding; it is not a
    // teardown failure and cannot change the primary's finalization.
    assert!(!outcome.any_failed);
    assert!(!outcome.aborted);
    assert!(outcome.secondary_publication_failed);
    assert_eq!(
        calls,
        vec![0, 1],
        "primary continues, secondary PR never runs after its failed push"
    );
    assert_eq!(
        run.state().publications[0].status,
        PublicationStatus::Denied {
            reason: PublicationDenial::NoGrant
        }
    );
    assert!(matches!(
        run.state().teardown_step_states[1].status,
        PhaseStepStatus::Succeeded
    ));
    assert!(matches!(
        run.state().teardown_step_states[2].status,
        PhaseStepStatus::Failed { .. }
    ));
    let cancelled = run
        .run_teardown_cancelled(&steps, &[false; 3], |_| {
            panic!("cancelled publication must not acquire a container or grant")
        })
        .unwrap();
    assert!(cancelled.cancelled);
    assert!(run
        .state()
        .teardown_step_states
        .iter()
        .all(|s| matches!(s.status, PhaseStepStatus::Skipped)));
    let mut changed = targets.clone();
    changed[0].1.binding = RepoBindingId::new();
    assert!(run.bind_publications(&changed).is_err());
}

#[test]
fn repository_summary_lines_cover_every_outcome_in_binding_order() {
    use awman::command::commands::worktree_lifecycle::RetainedCheckout;
    use awman::data::message::MessageLevel;
    let bindings: Vec<_> = (0..9)
        .map(|i| (RepoBindingId::new(), format!("repo{i}"), i == 0))
        .collect();
    let publications: Vec<_> = [
        PublicationStatus::Pushed {
            branch: "feature".into(),
            head: "123456789012abcdef".into(),
        },
        PublicationStatus::PullRequest {
            branch: "feature".into(),
            head: "123456789012abcdef".into(),
            url: "https://example.test/pull/1".into(),
            created: true,
        },
        PublicationStatus::Denied {
            reason: PublicationDenial::NoGrant,
        },
        PublicationStatus::Failed {
            message: "secret-marker-must-not-be-printed".into(),
        },
    ]
    .into_iter()
    .enumerate()
    .map(|(i, status)| RepoPublicationOutcome {
        binding: bindings[i].0,
        slug: bindings[i].1.clone(),
        status,
        retained_checkout: Some(format!("/kept/repo{i}")),
        last_published: None,
    })
    .collect();
    let retained: Vec<_> = [(true, false), (false, true), (true, true), (false, false)]
        .into_iter()
        .enumerate()
        .map(|(i, (dirty, ahead))| RetainedCheckout {
            slug: bindings[i + 4].1.clone(),
            path: format!("/kept/repo{}", i + 4).into(),
            branch: "feature".into(),
            dirty,
            ahead,
            head: None,
        })
        .collect();
    let lines = repository_summary(&bindings, &publications, &retained, &[bindings[8].0]);
    assert_eq!(lines.len(), bindings.len());
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(line.slug, format!("repo{i}"));
        assert_eq!(line.is_primary, i == 0);
        assert!(line.text.starts_with(&format!("Repository repo{i}: ")));
        assert!(!line.text.contains("secret-marker"));
        assert_eq!(
            line.level,
            if (2..8).contains(&i) {
                MessageLevel::Warning
            } else {
                MessageLevel::Info
            }
        );
    }
    assert!(lines[0]
        .text
        .contains("published branch feature at 123456789012; retained at /kept/repo0"));
    assert!(lines[1]
        .text
        .contains("pull request https://example.test/pull/1"));
    assert!(lines[2]
        .text
        .contains("publication denied (secondary_publication_no_grant); retained at /kept/repo2"));
    assert!(lines[3]
        .text
        .contains("publication failed; retained at /kept/repo3"));
    for (i, text) in [
        "uncommitted changes",
        "new commits",
        "new commits and uncommitted changes",
        "unchanged",
    ]
    .iter()
    .enumerate()
    {
        assert!(lines[i + 4]
            .text
            .contains(&format!("branch feature; {text}")));
    }
    assert_eq!(
        lines[8].text,
        "Repository repo8: unchanged; worktree removed"
    );
    // A failed primary merge in a project keeps the checkout (no merge-fix
    // agent is launched). Its usual lifecycle can supply the same facts.
    let kept_primary = RetainedCheckout {
        slug: bindings[0].1.clone(),
        path: "/kept/primary-merge".into(),
        branch: "feature".into(),
        dirty: false,
        ahead: true,
        head: None,
    };
    let primary = repository_summary(&bindings[..1], &[], &[kept_primary], &[]);
    assert!(primary[0].is_primary);
    assert!(primary[0].text.contains("retained at /kept/primary-merge"));
    assert!(primary[0].text.contains("new commits"));
}

#[test]
fn dirty_sources_stay_in_place_and_unchanged_secondaries_are_removed() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::dirty_sources_stay_in_place_and_unchanged_secondaries_are_removed");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    for binding in &f.pin.bindings {
        std::fs::write(binding.host_root.join("source-dirty.txt"), "not carried").unwrap();
    }
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    for checkout in &c {
        assert!(!checkout.run_checkout.join("source-dirty.txt").exists());
        assert!(checkout.original_root.join("source-dirty.txt").exists());
        assert_eq!(
            checkout.base,
            Some(git.head_sha(&checkout.original_root).unwrap())
        );
    }
    assert!(sink
        .0
        .iter()
        .any(|m| m.contains("web") && m.contains("does not include them")));
    let outcome = set.finalize_secondaries(&mut sink);
    assert_eq!(outcome.removed, vec![c[1].binding]);
    assert!(outcome.retained.is_empty());
    assert!(c[0].run_checkout.exists());
    assert!(!c[1].run_checkout.exists());
}

#[test]
fn a_live_run_owns_its_checkouts_and_only_a_later_resume_adopts_them() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::a_live_run_owns_its_checkouts_and_only_a_later_resume_adopts_them");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let plan = || {
        ProjectWorktreePlan::new(
            git.clone(),
            &f.pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
    };
    let mut first = plan().unwrap();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut first,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    // A second invocation of the same run is refused while the first is
    // live, before it can prepare, resume or adopt any checkout.
    let busy = match plan() {
        Ok(_) => panic!("a concurrent run must not plan the same checkouts"),
        Err(e) => e,
    };
    assert_eq!(busy.code(), "workflow_run_in_progress", "{busy}");
    assert!(c.iter().all(|c| c.run_checkout.exists()));
    // The first invocation ends without finalizing (for example it crashed):
    // its OS lock is released and a later run may resume.
    drop(first);
    let mut second = plan().unwrap();
    let primary = second.primary_lifecycle().unwrap();
    // A second fresh run cannot create the already checked out primary branch.
    assert!(git
        .create_worktree_logged(
            &c[0].original_root,
            primary.worktree_path(),
            primary.branch(),
            &mut sink
        )
        .is_err());
    // Explicit resume adopts both worktrees, with the same binding map.
    let resumed = second
        .after_primary(primary.worktree_path().to_owned(), false, &mut sink)
        .unwrap();
    for (before, after) in c.iter().zip(&resumed) {
        assert_eq!(before.run_checkout, after.run_checkout);
        assert_eq!(before.binding, after.binding);
        assert!(!after.created_by_run);
    }
    assert!(second.finalize_secondaries(&mut sink).removed.is_empty());
}

#[test]
fn finalization_respects_worktree_locks_and_preexisting_secondary_branches() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::finalization_respects_worktree_locks_and_preexisting_secondary_branches");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut sink = Sink::default();
    let web = &f.pin.bindings[1].host_root;
    let branch = "awman/workflow-demo";
    // A valuable pre-existing branch has no worktree when the run starts.
    s.command("git")
        .args(["branch", branch])
        .current_dir(web)
        .run()
        .assert_success();
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let c = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    s.command("git")
        .args(["worktree", "lock"])
        .arg(&c[1].run_checkout)
        .current_dir(web)
        .run()
        .assert_success();
    let out = set.finalize_secondaries(&mut sink);
    assert!(out.removed.is_empty());
    assert_eq!(out.retained[0].path, c[1].run_checkout);
    assert!(git.branch_exists(web, branch));
    s.command("git")
        .args(["worktree", "unlock"])
        .arg(&c[1].run_checkout)
        .current_dir(web)
        .run()
        .assert_success();
    let out = set.finalize_secondaries(&mut sink);
    assert_eq!(out.removed, vec![c[1].binding]);
    assert!(
        git.branch_exists(web, branch),
        "a pre-existing branch is never deleted"
    );
}

#[test]
fn a_secondary_branch_created_after_planning_is_never_deleted() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::a_secondary_branch_created_after_planning_is_never_deleted");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let web = &f.pin.bindings[1].host_root;
    let branch = "awman/workflow-demo";
    s.command("git")
        .args(["branch", branch])
        .current_dir(web)
        .run()
        .assert_success();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    let out = set.finalize_secondaries(&mut sink);
    assert_eq!(out.removed, vec![c[1].binding]);
    assert!(git.branch_exists(web, branch));
}

#[test]
fn automatic_publishing_targets_only_primary_and_fixed_identity_reaches_both_repositories() {
    use awman::data::{
        fs::auth_paths::AuthPathResolver, workflow_prerequisites::PrerequisiteStepKind,
    };
    use awman::engine::{
        overlay::{prerequisite_grants::GrantTarget, OverlayEngine},
        workflow::prerequisite_grants::{GitIdentityGrant, IdentitySource, PrerequisiteGrants},
    };
    let s = Arc::new(crate::support::sandbox("command::project::worktrees::teardown_effects::automatic_publishing_targets_only_primary_and_fixed_identity_reaches_both_repositories"));
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    let remotes: Vec<_> = (0..2)
        .map(|i| s.work().join(format!("remote{i}.git")))
        .collect();
    for (checkout, remote) in c.iter().zip(&remotes) {
        s.command("git")
            .args(["init", "--bare"])
            .arg(remote)
            .run()
            .assert_success();
        s.command("git")
            .args(["remote", "add", "origin"])
            .arg(remote)
            .current_dir(&checkout.run_checkout)
            .run()
            .assert_success();
        s.command("git")
            .args(["config", "user.name", "Local Identity"])
            .current_dir(&checkout.run_checkout)
            .run()
            .assert_success();
        s.command("git")
            .args(["config", "user.email", "local@example.test"])
            .current_dir(&checkout.run_checkout)
            .run()
            .assert_success();
        std::fs::write(checkout.run_checkout.join("change.txt"), "agent change").unwrap();
    }
    let grants = PrerequisiteGrants {
        run_identity: Some(GitIdentityGrant {
            name: "Run Author".into(),
            email: "run@example.test".into(),
            source: IdentitySource::Flag,
        }),
        ..Default::default()
    };
    let overlays = OverlayEngine::with_auth_resolver(AuthPathResolver::at_home(s.home()));
    struct WithIdentity {
        shell: Shell,
        identity: HashMap<String, String>,
    }
    impl AgentExec for WithIdentity {
        fn exec(
            &self,
            command: &str,
            env: Option<&HashMap<String, String>>,
        ) -> Result<ExecOutput, EngineError> {
            let mut merged = self.identity.clone();
            if let Some(env) = env {
                merged.extend(env.clone());
            }
            self.shell.exec(command, Some(&merged))
        }
    }
    let wf = workflow("[[teardown]]\ntype='commit_changes'\nmessage='api'\nadd_all=true\n[[teardown]]\ntype='commit_changes'\nrepo='web'\nmessage='web'\nadd_all=true\n[[teardown]]\ntype='push_branch'\n");
    let steps: Vec<_> = wf.teardown.iter().map(|e| e.step.clone()).collect();
    let mut run = engine(&f.session, &wf);
    let result = run
        .run_phase(PhaseKind::Teardown, &steps, &[false; 3], &[], |r| {
            let selected = if wf.teardown[r.index].repo.as_deref() == Some("web") {
                &c[1]
            } else {
                &c[0]
            };
            let grant = overlays.prerequisite_grant_overlays(
                &GrantTarget {
                    repo: Some(&selected.run_checkout),
                    git_source: None,
                    step_kind: PrerequisiteStepKind::of_teardown(&steps[r.index]),
                    phase: PhaseKind::Teardown,
                    container_home: Some("/root"),
                    remote: None,
                    session_git_socket: None,
                },
                &grants,
            )?;
            Ok(Box::new(WithIdentity {
                shell: Shell {
                    sandbox: s.clone(),
                    cwd: selected.run_checkout.clone(),
                },
                identity: grant.identity_env.into_iter().collect(),
            }))
        })
        .unwrap();
    assert!(!result.any_failed);
    for checkout in &c {
        let author = s
            .command("git")
            .args(["show", "-s", "--format=%an <%ae>"])
            .current_dir(&checkout.run_checkout)
            .run();
        author.assert_success();
        assert_eq!(author.stdout_text().trim(), "Run Author <run@example.test>");
    }
    let primary_remote = s
        .command("git")
        .args(["ls-remote", "--heads"])
        .arg(&remotes[0])
        .run();
    primary_remote.assert_success();
    assert!(primary_remote
        .stdout_text()
        .contains(&git.head_sha(&c[0].run_checkout).unwrap()));
    let secondary_remote = s
        .command("git")
        .args(["ls-remote", "--heads"])
        .arg(&remotes[1])
        .run();
    secondary_remote.assert_success();
    assert!(secondary_remote.stdout.is_empty());
    let out = set.finalize_secondaries(&mut sink);
    assert_eq!(out.retained[0].path, c[1].run_checkout);
    assert!(out.retained[0].ahead);
}

#[test]
fn resume_reports_clean_commits_from_the_previous_invocation() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::resume_reports_clean_commits_from_the_previous_invocation");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let plan = || {
        ProjectWorktreePlan::new(
            git.clone(),
            &f.pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
        .unwrap()
    };
    let mut first = plan();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut first,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    std::fs::write(
        c[1].run_checkout.join("committed.txt"),
        "previous agent work",
    )
    .unwrap();
    s.command("git")
        .args(["add", "-A"])
        .current_dir(&c[1].run_checkout)
        .run()
        .assert_success();
    s.command("git")
        .args([
            "-c",
            "user.name=Agent",
            "-c",
            "user.email=agent@example.test",
            "commit",
            "-m",
            "agent work",
        ])
        .current_dir(&c[1].run_checkout)
        .run()
        .assert_success();
    // The previous invocation has ended.
    drop(first);
    let mut resumed = plan();
    resumed
        .after_primary(c[0].run_checkout.clone(), false, &mut sink)
        .unwrap();
    let out = resumed.finalize_secondaries(&mut sink);
    assert_eq!(out.retained.len(), 1);
    assert!(out.retained[0].ahead);
    assert!(!out.retained[0].dirty);
    assert!(out.removed.is_empty());
}

#[cfg(unix)]
#[test]
fn a_commit_immediately_after_worktree_add_is_never_claimed_as_the_creation_base() {
    use std::os::unix::fs::PermissionsExt;
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::a_commit_immediately_after_worktree_add_is_never_claimed_as_the_creation_base");
    let f = fixture(&s, false, false);
    let plain = GitEngine::with_env(f.env.clone());
    let web = &f.pin.bindings[1].host_root;
    let tree = plain.worktree_path_named(web, "demo").unwrap();
    let original = plain.head_sha(web).unwrap();
    let real = s
        .command("sh")
        .args(["-c", "command -v git"])
        .run()
        .stdout_text();
    let bin = s.work().join("concurrent-bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Commit after Git allocated the checkout but before awman observes it.
    // The creation base must be captured before this writer can run.
    std::fs::write(bin.join("git"), format!(
        "#!/bin/sh\n'{real}' \"$@\"\nrc=$?\ncase \" $* \" in\n *\" worktree add \"*'{tree}'*) if [ $rc -eq 0 ]; then '{real}' -C '{tree}' -c user.name=Concurrent -c user.email=concurrent@example.test commit --allow-empty -m concurrent >/dev/null || exit 1; fi;;\nesac\nexit $rc\n",
        real = real.trim(), tree = tree.display(),
    )).unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut vars: std::collections::BTreeMap<String, String> = s
        .env()
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    vars.insert(
        "PATH".into(),
        format!("{}:{}", bin.display(), vars.get("PATH").unwrap()),
    );
    let git = Arc::new(GitEngine::with_env(
        awman::data::config::env::EnvSnapshot::from_full_env(vars)
            .with_invocation(s.work(), vec!["awman".into()]),
    ));
    let mut set = ProjectWorktreePlan::new(
        git,
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut set,
        &plain,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    assert_eq!(c[1].base.as_deref(), Some(original.as_str()));
    assert_ne!(plain.head_sha(&c[1].run_checkout).unwrap(), original);
    let out = set.finalize_secondaries(&mut sink);
    assert!(out.removed.is_empty());
    assert!(out.retained[0].ahead && !out.retained[0].dirty);
    assert!(tree.exists());
}

#[test]
fn recreating_the_primary_does_not_adopt_the_previous_runs_secondaries() {
    use awman::command::{
        commands::worktree_lifecycle::PrimaryWorktree, project::worktree_guard::CreatedWorktree,
    };
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::recreating_the_primary_does_not_adopt_the_previous_runs_secondaries");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let plan = || {
        ProjectWorktreePlan::new(
            git.clone(),
            &f.pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
        .unwrap()
    };
    let mut first = plan();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut first,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    // The previous invocation has ended.
    drop(first);
    let mut fresh = plan();
    // The command observed a primary path, then the user explicitly recreated
    // it. `reused` describes that observation; `created` proves what happened.
    git.remove_worktree_logged(&c[0].original_root, &c[0].run_checkout, &mut sink)
        .unwrap();
    git.delete_branch_logged(&c[0].original_root, &c[0].branch, &mut sink)
        .unwrap();
    let (branch_created, base) = git
        .create_worktree_tracked_logged(
            &c[0].original_root,
            &c[0].run_checkout,
            &c[0].branch,
            &mut sink,
        )
        .unwrap();
    let result = fresh.after_primary_guarded(
        PrimaryWorktree {
            path: c[0].run_checkout.clone(),
            reused: true,
            branch: Some(c[0].branch.clone()),
            created: Some(CreatedWorktree {
                branch: c[0].branch.clone(),
                commit: Some(base),
                branch_created,
            }),
            resumed: false,
        },
        &mut sink,
    );
    assert!(
        matches!(result, Err(CommandError::WorktreeExists { ref path, .. }) if *path == c[1].run_checkout)
    );
    assert!(
        !c[0].run_checkout.exists(),
        "unused recreated primary is rolled back"
    );
    assert!(
        c[1].run_checkout.exists(),
        "the old secondary remains untouched"
    );
}

#[tokio::test]
async fn recreate_resets_every_repository_and_tracks_the_new_checkouts() {
    use awman::command::commands::{
        api_server::event_bus::EventBus,
        worktree_lifecycle::{ExistingWorktreeChoice, ExistingWorktreeDecision},
    };
    use awman::frontend::api::command_frontend::ApiDispatchFrontend;
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::recreate_resets_every_repository_and_tracks_the_new_checkouts");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let plan = || {
        ProjectWorktreePlan::new(
            git.clone(),
            &f.pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
        .unwrap()
    };
    let mut first = plan();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut first,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    // Both repositories contain previous run commits and uncommitted files.
    for checkout in &c {
        std::fs::write(checkout.run_checkout.join("work.txt"), "old run\n").unwrap();
        for args in [
            vec!["add", "-A"],
            vec![
                "-c",
                "user.name=Agent",
                "-c",
                "user.email=agent@example.test",
                "commit",
                "-q",
                "-m",
                "primary work",
            ],
        ] {
            s.command("git")
                .args(args)
                .current_dir(&checkout.run_checkout)
                .run()
                .assert_success();
        }
        std::fs::write(checkout.run_checkout.join("untracked.txt"), "old edits\n").unwrap();
    }
    drop(first);
    let mut again = plan();
    let bus = EventBus::new(64);
    let mut frontend = ApiDispatchFrontend::new("exec workflow", &[], bus.sender());
    // The production static/dynamic commands prepare a cloned primary
    // lifecycle, then hand its creation evidence back to the set.
    let mut primary = again.primary_lifecycle().unwrap();
    let path = primary
        .prepare_with_existing(
            &mut frontend,
            ExistingWorktreeChoice::Explicit(ExistingWorktreeDecision::Recreate),
        )
        .await
        .unwrap();
    let (fresh, guard) = again
        .after_primary_guarded(
            awman::command::commands::worktree_lifecycle::PrimaryWorktree {
                path,
                reused: true,
                branch: Some(primary.branch().into()),
                created: primary.created_worktree().cloned(),
                resumed: false,
            },
            &mut sink,
        )
        .unwrap();
    for (old, new) in c.iter().zip(&fresh) {
        assert_eq!(old.binding, new.binding);
        assert_eq!(old.run_checkout, new.run_checkout);
        assert!(new.created_by_run);
        assert!(!new.run_checkout.join("work.txt").exists());
        assert!(!new.run_checkout.join("untracked.txt").exists());
        assert_eq!(
            git.head_sha(&new.run_checkout).unwrap(),
            git.head_sha(&new.original_root).unwrap()
        );
    }
    // A later prelaunch failure cleans up both new worktrees and branches.
    guard.cleanup(&mut sink);
    for checkout in &fresh {
        assert!(!checkout.run_checkout.exists());
        assert!(!git.branch_exists(&checkout.original_root, &checkout.branch));
    }
}

#[test]
fn summary_reports_work_after_publication_and_keeps_an_earlier_push() {
    use awman::command::commands::worktree_lifecycle::RetainedCheckout;
    let bindings = vec![(RepoBindingId::new(), "web".to_string(), false)];
    let pushed = PublicationStatus::Pushed {
        branch: "feature".into(),
        head: "aaaaaaaaaaaa1111".into(),
    };
    let publication = |status: PublicationStatus, last: Option<PublicationStatus>| {
        vec![RepoPublicationOutcome {
            binding: bindings[0].0,
            slug: "web".into(),
            status,
            retained_checkout: Some("/kept/web".into()),
            last_published: last,
        }]
    };
    let checkout = |dirty: bool, head: &str| RetainedCheckout {
        slug: "web".into(),
        path: "/kept/web".into(),
        branch: "feature".into(),
        dirty,
        ahead: true,
        head: Some(head.into()),
    };
    // Unchanged since the push: nothing more to report.
    let lines = repository_summary(
        &bindings,
        &publication(pushed.clone(), None),
        &[checkout(false, "aaaaaaaaaaaa1111")],
        &[],
    );
    assert!(
        !lines[0].text.contains("since publication"),
        "{}",
        lines[0].text
    );
    // A later teardown step committed and left files: both are reported.
    let lines = repository_summary(
        &bindings,
        &publication(pushed.clone(), None),
        &[checkout(true, "bbbbbbbbbbbb2222")],
        &[],
    );
    assert!(
        lines[0]
            .text
            .contains("new commits and uncommitted changes since publication"),
        "{}",
        lines[0].text
    );
    // A failed pull request after a successful push does not hide the push.
    let lines = repository_summary(
        &bindings,
        &publication(
            PublicationStatus::Failed {
                message: "x".into(),
            },
            Some(pushed),
        ),
        &[],
        &[],
    );
    assert!(
        lines[0]
            .text
            .contains("publication failed; branch feature was published earlier at aaaaaaaaaaaa"),
        "{}",
        lines[0].text
    );
}

#[test]
fn resume_refuses_a_secondary_on_another_branch_and_a_stale_branch_is_announced() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::resume_refuses_a_secondary_on_another_branch_and_a_stale_branch_is_announced");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let plan = || {
        ProjectWorktreePlan::new(
            git.clone(),
            &f.pin,
            uuid::Uuid::new_v4(),
            &name(),
            WorkspaceAccess::ReadWrite,
        )
        .and_then(ProjectWorktreePlan::lease)
        .unwrap()
    };
    // A branch with the run's name already exists in web before the run.
    let branch = plan().primary_lifecycle().unwrap().branch().to_string();
    s.command("git")
        .args(["branch", &branch])
        .current_dir(&f.pin.bindings[1].host_root)
        .run()
        .assert_success();
    let mut first = plan();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut first,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    assert!(
        sink.0
            .iter()
            .any(|m| m.contains("repository 'web': branch") && m.contains("already exists")),
        "{:?}",
        sink.0
    );
    // The user switches the web checkout to another branch, then resumes.
    s.command("git")
        .args(["switch", "-q", "-c", "hotfix"])
        .current_dir(&c[1].run_checkout)
        .run()
        .assert_success();
    drop(first);
    let mut resumed = plan();
    let error = resumed
        .after_primary(c[0].run_checkout.clone(), false, &mut sink)
        .unwrap_err();
    assert_eq!(error.code(), "project_worktree_branch_mismatch", "{error}");
    assert!(error.to_string().contains("hotfix"), "{error}");
    assert!(c[1].run_checkout.exists());
}

/// The teardown cwd is decided by the production selection (`step_view`,
/// defaulting to the primary), not by the test: `repo='web'` commits only
/// web and an entry without `repo` commits only the primary.
#[test]
fn commit_changes_cwd_follows_the_entry_selector_and_defaults_to_the_primary() {
    let s = Arc::new(crate::support::sandbox("command::project::worktrees::teardown_effects::commit_changes_cwd_follows_the_entry_selector_and_defaults_to_the_primary"));
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let checkouts = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    let plan = super::try_plan_for(&f, &checkouts);
    if cfg!(windows) {
        let error = plan.unwrap_err();
        assert_eq!(error.code(), "project_workspace_invalid");
        assert!(error.to_string().contains("unsupported on Windows"));
        return;
    }
    let plan = plan.unwrap();
    for c in &checkouts {
        std::fs::write(c.run_checkout.join("dirty.txt"), "agent work").unwrap();
        for (key, value) in [("user.name", "Run"), ("user.email", "run@example.test")] {
            s.command("git")
                .args(["config", key, value])
                .current_dir(&c.run_checkout)
                .run()
                .assert_success();
        }
    }
    let host_cwd = |repo: Option<&str>| {
        let (view, cwd) = plan
            .step_view(repo, None, WorkspaceAccess::ReadWrite)
            .unwrap();
        let guest = cwd.unwrap_or_else(|| view.primary_cwd().to_path_buf());
        plan.repos()
            .iter()
            .find(|r| guest.starts_with(&r.guest_path))
            .map(|r| r.host_path.join(guest.strip_prefix(&r.guest_path).unwrap()))
            .unwrap()
    };
    for (body, committed, untouched) in [
        (
            "[[teardown]]\ntype='commit_changes'\nrepo='web'\nmessage='web'\nadd_all=true\n",
            1,
            0,
        ),
        (
            "[[teardown]]\ntype='commit_changes'\nmessage='primary'\nadd_all=true\n",
            0,
            1,
        ),
    ] {
        let wf = workflow(body);
        let steps: Vec<_> = wf.teardown.iter().map(|e| e.step.clone()).collect();
        let selector = wf.teardown[0].repo.clone();
        let mut run = engine(&f.session, &wf);
        let before = git.head_sha(&checkouts[untouched].run_checkout).unwrap();
        let outcome = run
            .run_phase(PhaseKind::Teardown, &steps, &[false], &[], |_| {
                Ok(Box::new(Shell {
                    sandbox: s.clone(),
                    cwd: host_cwd(selector.as_deref()),
                }))
            })
            .unwrap();
        assert!(!outcome.any_failed, "{body}");
        assert!(
            git.is_clean(&checkouts[committed].run_checkout).unwrap(),
            "{body}"
        );
        assert!(
            !git.is_clean(&checkouts[untouched].run_checkout).unwrap(),
            "{body}"
        );
        assert_eq!(
            git.head_sha(&checkouts[untouched].run_checkout).unwrap(),
            before
        );
        // Restore the dirty file for the next case.
        std::fs::write(checkouts[committed].run_checkout.join("dirty2.txt"), "x").unwrap();
    }
}

#[test]
fn a_removed_worktree_whose_branch_was_kept_is_reported_as_removed() {
    let s = crate::support::sandbox("command::project::worktrees::teardown_effects::a_removed_worktree_whose_branch_was_kept_is_reported_as_removed");
    let f = fixture(&s, false, false);
    let git = Arc::new(GitEngine::with_env(f.env.clone()));
    let mut set = ProjectWorktreePlan::new(
        git.clone(),
        &f.pin,
        uuid::Uuid::new_v4(),
        &name(),
        WorkspaceAccess::ReadWrite,
    )
    .and_then(ProjectWorktreePlan::lease)
    .unwrap();
    let mut sink = Sink::default();
    let c = prepare_all(
        &mut set,
        &git,
        &f.pin.primary_binding().host_root,
        &mut sink,
    )
    .unwrap();
    // A held ref lock makes the branch deletion fail after the directory goes.
    let lock = c[1]
        .original_root
        .join(".git/refs/heads")
        .join(format!("{}.lock", c[1].branch));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "").unwrap();
    let mut report = Sink::default();
    let out = set.finalize_secondaries(&mut report);
    std::fs::remove_file(&lock).unwrap();
    assert!(!c[1].run_checkout.exists());
    assert!(git.branch_exists(&c[1].original_root, &c[1].branch));
    assert_eq!(out.removed, vec![c[1].binding]);
    assert!(out.retained.is_empty());
    assert!(
        report.0.iter().any(|m| m.contains("was kept")),
        "{:?}",
        report.0
    );
    let lines = repository_summary(
        &[(c[1].binding, "web".into(), false)],
        &[],
        &out.retained,
        &out.removed,
    );
    assert!(
        !lines[0].text.contains("no publication requested"),
        "{}",
        lines[0].text
    );
}
