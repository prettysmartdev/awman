//! Workflow admission refuses before any side effect, by the policy step
//! `chat` uses, and judges every step and `on_failure` agent.
use super::*;
use awman_test_support::{TestCase, TestSandbox};

/// The definitions an admission check reads, resolved off the executor as
/// production resolves them.
fn definitions(
    admission: &WorkflowAdmission<'_>,
    agents: impl IntoIterator<Item = AgentName>,
) -> AgentDefinitions {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(admission.definitions(agents))
        .unwrap()
}

/// [`definitions`] of every agent `workflow` launches.
fn launched_definitions(
    admission: &WorkflowAdmission<'_>,
    workflow: &Workflow,
) -> AgentDefinitions {
    let names = admission
        .launched(workflow)
        .unwrap()
        .iter()
        .filter_map(|launched| AgentName::new(launched.agent).ok())
        .collect::<Vec<_>>();
    definitions(admission, names)
}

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
    yolo_explicit: bool,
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
        yolo_explicit,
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
        stored_prerequisite_policy: None,
        overlay_source: crate::data::config::overlays::OverlaySource::Cli,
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
    let admission = WorkflowAdmission::new(
        &session,
        flags,
        &engines,
        ProfileScope::Owner(None),
        WorkspaceAccess::ReadWrite,
    )?;
    admission
        .check(
            &workflow,
            &admission.launched(&workflow)?,
            &mut launched_definitions(&admission, &workflow),
            &mut Quiet,
        )
        .map(drop)
}

/// An implied yolo (`--dynamic`, squad, the API default) is admitted for
/// every agent that has one, as an explicit one is.
#[test]
fn an_implied_yolo_is_admitted_for_every_step_agent() {
    let s = sandbox(
        "command::commands::workflow_admission::an_implied_yolo_is_admitted_for_every_step_agent",
    );
    for agent in ["claude", "cursor", "opencode-v2", "aw"] {
        let toml = format!("[[step]]\nname = 'edit'\nagent = '{agent}'\nprompt = 'e'\n");
        for explicit in [false, true] {
            check(&s, &toml, &flags(true, explicit, false, false)).unwrap();
        }
        // Three of them have no `--auto`: a defaulted one is dropped.
        check(&s, &toml, &flags(false, false, true, false)).unwrap();
        let explicit = check(&s, &toml, &flags(false, false, true, true));
        assert_eq!(explicit.is_ok(), agent == "claude", "{agent}");
    }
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

/// Collects what admission writes.
#[derive(Default)]
struct Recorded(Vec<UserMessage>);
impl UserMessageSink for Recorded {
    fn write_message(&mut self, message: UserMessage) {
        self.0.push(message);
    }
    fn replay_queued(&mut self) {}
}

#[test]
fn acp_launch_mode_refuses_an_acp_agent_typed_and_warns_once_per_fallback_agent() {
    let s = sandbox("command::commands::workflow_admission::acp_launch_mode_refuses_an_acp_agent_typed_and_warns_once_per_fallback_agent");
    let mut flags = flags(false, false, false, false);
    flags.launch_mode = Some(crate::data::config::agents::LaunchMode::Acp);
    // The default `agents.acpFallback: error` refuses an agent with no ACP.
    let error = check(&s, "[[step]]\nname = 'a'\nprompt = 'p'\n", &flags).unwrap_err();
    assert!(
        matches!(&error, CommandError::WorkflowAcpFallbackRefused { label, agent }
            if label == "workflow step 'a'" && agent == "codex"),
        "{error:?}"
    );

    awman_test_support::fixtures::ConfigTree::new()
        .global(serde_json::json!({"agents":{"acpFallback":"stdio"}}))
        .write(&s, None);
    let session = session(&s);
    let engines = Engines::for_env(session.env().clone()).unwrap();
    let admission = WorkflowAdmission::new(
        &session,
        &flags,
        &engines,
        ProfileScope::Owner(None),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let parse = |toml: &str| {
        Workflow::parse(toml, crate::data::workflow_definition::WorkflowFormat::Toml).unwrap()
    };

    // Two codex steps and a claude step: neither agent has ACP, so each
    // falls back to stdio, warned once per agent however often it is
    // admitted.
    let workflow = parse(
        "[[step]]\nname = 'a'\nprompt = 'p'\n\n[[step]]\nname = 'b'\nprompt = 'p'\n\n\
         [[step]]\nname = 'c'\nagent = 'claude'\nprompt = 'p'\n",
    );
    let mut sink = Recorded::default();
    admission
        .check(
            &workflow,
            &admission.launched(&workflow).unwrap(),
            &mut launched_definitions(&admission, &workflow),
            &mut sink,
        )
        .unwrap();
    // A repair attempt, and a dynamic admission of the same agent.
    admission
        .check(
            &workflow,
            &admission.launched(&workflow).unwrap(),
            &mut launched_definitions(&admission, &workflow),
            &mut sink,
        )
        .unwrap();
    admission
        .check_dynamic(
            &WorkflowAgent::named(
                "leader",
                AgentName::new("codex").unwrap(),
                WorkspaceAccess::ReadWrite,
                false,
                None,
            ),
            &[],
            &Default::default(),
            &mut definitions(&admission, [AgentName::new("codex").unwrap()]),
            &mut sink,
        )
        .unwrap();
    let warnings: Vec<_> = sink.0.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    for agent in ["codex", "claude"] {
        assert!(
            warnings
                .iter()
                .any(|w| w.contains(&format!("agent '{agent}'"))
                    && w.contains("`awman config set agents.acpFallback error`")),
            "{warnings:?}"
        );
    }

    // An agent that supports ACP is refused, typed, naming the step.
    let workflow = parse("[[step]]\nname = 'acp'\nagent = 'opencode'\nprompt = 'p'\n");
    let error = admission
        .check(
            &workflow,
            &admission.launched(&workflow).unwrap(),
            &mut launched_definitions(&admission, &workflow),
            &mut sink,
        )
        .unwrap_err();
    assert!(
        matches!(&error, CommandError::WorkflowAcpUnsupported { label, agent }
            if label == "workflow step 'acp'" && agent == "opencode"),
        "{error:?}"
    );
    assert_eq!(error.code(), "workflow_acp_unsupported");
    assert_eq!(
        error.stage(),
        crate::command::error::failure_stages::PREFLIGHT
    );
    assert!(error
        .to_string()
        .contains("`awman config set agents.launchMode stdio`"));
    s.finish();
}

/// Round 5 finding 4: a configured `defaultLeader` whose admission is
/// refused names where it was configured, keeping the refusal's type and
/// code; an offered agent's refusal is its own.
#[test]
fn a_configured_leaders_admission_refusal_names_its_origin() {
    let s = sandbox("command::commands::workflow_admission::a_configured_leaders_admission_refusal_names_its_origin");
    awman_test_support::fixtures::ConfigTree::new()
        .global(serde_json::json!({"workflows":{"dynamic":{"defaultLeader":"codex::model"}}}))
        .write(&s, None);
    let session = session(&s);
    let engines = Engines::for_env(session.env().clone()).unwrap();
    let mut flags = flags(false, false, false, false);
    flags.dynamic = true;
    // The default `agents.acpFallback: error` refuses an agent with no ACP.
    flags.launch_mode = Some(crate::data::config::agents::LaunchMode::Acp);
    let dynamic =
        crate::command::commands::workflow_preflight::resolve_dynamic_workflows(&session, &flags)
            .unwrap();
    let choice = crate::command::commands::workflow_preflight::resolve_leader_model(
        &flags, &session, &dynamic,
    )
    .unwrap();
    assert_eq!(choice.agent.as_str(), "codex");
    let agent = |label: &str, name: &str| {
        WorkflowAgent::named(
            label,
            AgentName::new(name).unwrap(),
            WorkspaceAccess::ReadWrite,
            true,
            None,
        )
    };
    let leader = agent("leader", "codex");
    {
        let admission = WorkflowAdmission::new(
            &session,
            &flags,
            &engines,
            ProfileScope::Owner(None),
            WorkspaceAccess::ReadWrite,
        )
        .unwrap();
        let error = admission
            .check_dynamic(
                &leader,
                &[],
                &choice.origin,
                &mut definitions(&admission, [leader.agent.clone()]),
                &mut Quiet,
            )
            .unwrap_err();
        assert!(
            matches!(&error, CommandError::LeaderConfigured { origin, error, .. }
                if origin.contains("workflows.dynamic.defaultLeader")
                    && matches!(**error, CommandError::WorkflowAcpFallbackRefused { .. })),
            "{error:?}"
        );
        assert_eq!(error.code(), "workflow_acp_fallback_refused");
        assert_eq!(error.exit_code(), 1);
        assert!(
            error
                .to_string()
                .contains("`awman exec workflow --dynamic --leader <agent::model>`"),
            "{error}"
        );
    }

    // An offered agent's refusal is its own, not the leader's.
    awman_test_support::fixtures::ConfigTree::new()
        .global(serde_json::json!({
            "workflows":{"dynamic":{"defaultLeader":"codex::model"}},
            "agents":{"acpFallback":"stdio"}
        }))
        .write(&s, None);
    let session = self::session(&s);
    let admission = WorkflowAdmission::new(
        &session,
        &flags,
        &engines,
        ProfileScope::Owner(None),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let error = admission
        .check_dynamic(
            &leader,
            &[agent("agent 'opencode' offered to the leader", "opencode")],
            &choice.origin,
            &mut definitions(
                &admission,
                [leader.agent.clone(), AgentName::new("opencode").unwrap()],
            ),
            &mut Quiet,
        )
        .unwrap_err();
    assert!(
        matches!(&error, CommandError::WorkflowAcpUnsupported { agent, .. } if agent == "opencode"),
        "{error:?}"
    );
    s.finish();
}

/// WI 0142 §2: every step and `on_failure` agent leaves admission carrying
/// the definition it was judged by, and the run's admitted map (what the step
/// factory and dynamic leader launch from) holds exactly those snapshots.
#[test]
fn admitted_steps_and_remediations_carry_the_definition_they_were_judged_by() {
    let s = sandbox("command::commands::workflow_admission::admitted_steps_and_remediations_carry_the_definition_they_were_judged_by");
    let toml = "[[setup]]\ntype = 'run_shell'\ncommand = 'true'\n\n[setup.on_failure]\nagent = 'claude'\nprompt = 'fix'\nmax_attempts = 1\n\n[[step]]\nname = 'work'\nprompt = 'w'\n";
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
    let admitted = admission
        .check(
            &workflow,
            &admission.launched(&workflow).unwrap(),
            &mut launched_definitions(&admission, &workflow),
            &mut Quiet,
        )
        .unwrap();
    assert_eq!(admitted.len(), 2);
    let map = AdmittedDefinitions::of(&admitted);
    for agent in &admitted {
        let definition = agent.definition.as_ref().expect("an admitted definition");
        assert_eq!(definition.name, agent.agent.as_str(), "{}", agent.label);
        assert!(std::sync::Arc::ptr_eq(
            &map.get(&agent.agent).unwrap().definition(),
            &definition.definition()
        ));
        assert!(std::sync::Arc::ptr_eq(
            &admission
                .admitted_definitions()
                .get(&agent.agent)
                .unwrap()
                .definition(),
            &definition.definition()
        ));
    }
    // An agent the run never admitted has no snapshot to launch from.
    assert!(map.get(&AgentName::new("cline").unwrap()).is_none());
    s.finish();
}

/// WI 0142 §2: the capability validator runs in workflow admission, so an
/// interactive OpenCode v2 step with a model and an explicit yolo is refused
/// with the typed capability error before anything is prepared.
#[test]
fn an_interactive_model_fallback_step_with_explicit_yolo_is_refused_at_admission() {
    let s = sandbox("command::commands::workflow_admission::an_interactive_model_fallback_step_with_explicit_yolo_is_refused_at_admission");
    let toml =
        "[[step]]\nname = 'ui'\nagent = 'opencode-v2'\nmodel = 'provider/model'\nprompt = 'u'\n";
    let mut interactive = flags(true, true, false, false);
    interactive.non_interactive = false;
    let error = check(&s, toml, &interactive).unwrap_err();
    assert!(
        matches!(
            error,
            CommandError::Engine(EngineError::AgentModeUnsupported { mode: "yolo", .. })
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("workflow step 'ui'"), "{error}");
    // An implied one is not applied there instead, with the usual warning.
    interactive.yolo_explicit = false;
    check(&s, toml, &interactive).unwrap();
    // Headless, the fallback interface is not used and the step is admitted.
    check(&s, toml, &flags(true, true, false, false)).unwrap();
    s.finish();
}

/// A generated workflow or repair must use the pool's original admission,
/// including image recipes, after a custom definition is edited and approved.
#[tokio::test]
async fn generated_workflow_keeps_the_admitted_pool_definition() {
    use crate::engine::agent::AgentRegistry;
    let s = sandbox("command::commands::workflow_admission::generated_workflow_keeps_the_admitted_pool_definition");
    let session = session(&s);
    let agent = AgentName::new("reviewer").unwrap();
    let path = session
        .definition_root()
        .join(".awman/agents/reviewer.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let write = |flag: &str| {
        std::fs::write(&path, format!("schema = 1\ndisplay_name = \"Reviewer\"\n[run]\ncommand = [\"reviewer\"]\nnon_interactive = \"--print\"\n[modes]\nyolo = [\"{flag}\"]\n[image]\ninstall = [\"echo {flag}\"]\n")).unwrap();
        let untrusted =
            AgentRegistry::load_untrusted(session.env(), &agent, Some(session.definition_root()))
                .unwrap();
        AgentRegistry::record_approval(
            session.env(),
            untrusted.definition(),
            Some(session.definition_root()),
        )
        .unwrap();
    };
    write("--admitted");
    let engines = Engines::for_env(session.env().clone()).unwrap();
    let flags = flags(false, false, false, false);
    let admission = WorkflowAdmission::new(
        &session,
        &flags,
        &engines,
        ProfileScope::Owner(None),
        WorkspaceAccess::ReadWrite,
    )
    .unwrap();
    let workflow = Workflow::parse(
        "[[step]]\nname = \"review\"\nagent = \"reviewer\"\nprompt = \"review\"\n",
        crate::data::workflow_definition::WorkflowFormat::Toml,
    )
    .unwrap();
    let launched = admission.launched(&workflow).unwrap();
    let mut first = admission.launched_definitions(&launched).await.unwrap();
    let admitted = admission
        .check(&workflow, &launched, &mut first, &mut Quiet)
        .unwrap();
    let original = admitted[0].definition.as_ref().unwrap().definition();
    write("--replacement");
    assert_ne!(
        AgentRegistry::resolve_for_session(&session, &agent)
            .unwrap()
            .definition(),
        original
    );
    let mut later = admission.launched_definitions(&launched).await.unwrap();
    let later = admission
        .check(&workflow, &launched, &mut later, &mut Quiet)
        .unwrap();
    assert_eq!(later[0].definition.as_ref().unwrap().definition(), original);
    assert_eq!(
        admission
            .admitted_definitions()
            .resolve_for(&engines, &session, &agent)
            .await
            .unwrap()
            .definition(),
        original
    );
    s.finish();
}
