//! Workflow admission refuses before any side effect, by the policy step
//! `chat` uses, and judges every step and `on_failure` agent.
use super::*;
use awman_test_support::{TestCase, TestSandbox};

fn sandbox(id: &'static str) -> TestSandbox {
    TestSandbox::for_test(TestCase::component(id))
}

fn session(s: &TestSandbox) -> Session {
    Session::open_at_directory_root(
        s.work(),
        crate::data::session::SessionOpenOptions {
            env: Some(crate::data::config::env::EnvSnapshot::from_full_env(
                s.env()
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            v.to_string_lossy().into_owned(),
                        )
                    })
                    .collect(),
            )),
            ..Default::default()
        },
    )
    .unwrap()
}

fn flags(
    yolo: bool,
    yolo_authorized: bool,
    auto: bool,
    auto_explicit: bool,
) -> ExecWorkflowCommandFlags {
    ExecWorkflowCommandFlags {
        workflow: Some("workflow.toml".into()),
        work_item: None,
        non_interactive: true,
        plan: false,
        allow_docker: false,
        worktree: false,
        yolo,
        yolo_authorized,
        auto,
        auto_explicit,
        agent: Some("codex".into()),
        model: None,
        launch_mode: None,
        overlay: vec![],
        agent_flags: None,
        max_concurrent: None,
        dynamic: false,
        leader: None,
        on_dirty_merge_target: None,
        on_merge_failure: None,
        on_existing_worktree: None,
        prerequisites: Default::default(),
        squad_task_prerequisites: None,
    }
}

struct Quiet;
impl UserMessageSink for Quiet {
    fn write_message(&mut self, _: UserMessage) {}
    fn replay_queued(&mut self) {}
}

fn check(
    s: &TestSandbox,
    toml: &str,
    flags: &ExecWorkflowCommandFlags,
) -> Result<(), CommandError> {
    let session = session(s);
    let engines = Engines::for_env(session.env().clone()).unwrap();
    let workflow =
        Workflow::parse(toml, crate::data::workflow_definition::WorkflowFormat::Toml).unwrap();
    WorkflowAdmission::new(
        &session,
        flags,
        &engines,
        ProfileScope::Owner(None),
        WorkspaceAccess::ReadWrite,
    )?
    .check(&workflow, &mut Quiet)
    .map(drop)
}

#[test]
fn a_strict_step_agent_is_refused_up_front_under_an_implied_yolo() {
    let s = sandbox("command::commands::workflow_admission::a_strict_step_agent_is_refused_up_front_under_an_implied_yolo");
    let toml = "[[step]]\nname = 'plan'\nprompt = 'p'\n\n[[step]]\nname = 'edit'\nagent = 'cursor'\nprompt = 'e'\ndepends_on = ['plan']\n";
    let error = check(&s, toml, &flags(true, false, false, false))
        .unwrap_err()
        .to_string();
    assert!(error.contains("workflow step 'edit'"), "{error}");
    assert!(error.contains("requires an explicit --yolo"), "{error}");
    // An explicit --yolo authorizes it.
    check(&s, toml, &flags(true, true, false, false)).unwrap();
    s.finish();
}

#[test]
fn an_explicit_mode_a_step_agent_cannot_deliver_is_refused_and_a_default_is_not() {
    let s = sandbox("command::commands::workflow_admission::an_explicit_mode_a_step_agent_cannot_deliver_is_refused_and_a_default_is_not");
    let toml = "[[step]]\nname = 'review'\nagent = 'copilot'\nprompt = 'r'\n";
    let error = check(&s, toml, &flags(false, false, true, true))
        .unwrap_err()
        .to_string();
    assert!(error.contains("workflow step 'review'"), "{error}");
    assert!(error.contains("no equivalent of --auto"), "{error}");
    check(&s, toml, &flags(false, false, true, false)).unwrap();
    s.finish();
}

#[test]
fn an_on_failure_agent_defaults_to_the_configured_agent_and_is_admitted_too() {
    let s = sandbox("command::commands::workflow_admission::an_on_failure_agent_defaults_to_the_configured_agent_and_is_admitted_too");
    let toml = "[[setup]]\ntype = 'run_shell'\ncommand = 'true'\n\n[setup.on_failure]\nprompt = 'fix'\nmax_attempts = 1\n\n[[step]]\nname = 'work'\nprompt = 'w'\n";
    let session = session(&s);
    let engines = Engines::for_env(session.env().clone()).unwrap();
    let flags = flags(false, false, false, false);
    let workflow =
        Workflow::parse(toml, crate::data::workflow_definition::WorkflowFormat::Toml).unwrap();
    let admission = WorkflowAdmission::new(
        &session,
        &flags,
        &engines,
        ProfileScope::Owner(None),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let agents = admission
        .agents_of(&workflow, &admission.launched(&workflow).unwrap())
        .unwrap();
    let remediation = agents
        .iter()
        .find(|a| a.label == "setup step 0 on_failure agent")
        .expect("the on_failure agent is admitted");
    // `--agent codex` is the invocation's configured agent; not `claude`.
    assert_eq!(remediation.agent.as_str(), "codex");
    s.finish();
}
